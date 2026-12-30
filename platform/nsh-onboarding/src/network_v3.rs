//! Network governance, scoped invitations, member relay, and virtual networking.

use std::{
    cell::RefCell,
    rc::Rc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use miocube_types::{device::DeviceAction, host_ipc::LocalApiAccessTier};
use nsh_core::{
    element::{clipboard_text, dynamic, each, set_interval, when},
    prelude::*,
};

use crate::{
    devices_v3::device_name,
    node::{
        AclService, Action, Device, GuestSummary, HostFeaturesSnapshot, OneShotSecretKind,
        PendingRequest, PrecodeState, PrecodeSummary, Snapshot,
    },
    onboarding_v3::{
        QrCallbacks, camera_button, invitation_code, load_qr_button, node_id_disclosure,
        received_link,
    },
    recovery_v3::{Dispatch, button_row, recovery_view, text_field},
    ui_icons::{UiIcon, icon_view},
    ui_kit::{
        ButtonVariant, Tone, UiPalette, action_button, action_button_sm, action_button_xs, badge,
        card, copy_local_only_secret, empty_state, grouped_node_id, inline_note, kv_row,
        modal_backdrop_card, row_item, row_list, section_block_header, section_header,
        short_node_id, tab_button, underline_tab_bar, underline_tab_button,
    },
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NetworkTab {
    #[default]
    Members,
    Invites,
    Relay,
    VirtualNetwork,
    Recovery,
}

/// Mount on the network route. Keep `tab` in the shell so shortcuts can select
/// a tab directly. `qr` reuses the shell's invitation encoder and QR decoder.
pub fn network_view(
    state: Signal<Snapshot>,
    tab: Signal<NetworkTab>,
    send: impl Fn(Action) + 'static,
    qr: QrCallbacks,
    p: UiPalette,
) -> AnyElement {
    let send: Dispatch = Rc::new(send);
    let count = computed(move || state.with(|s| if can_approve(s) { s.requests.len() } else { 0 }));
    let administrator = computed(move || state.with(can_approve));
    let member = computed(move || state.with(|s| s.virtual_network_member().is_ok()));
    let invite = signal(false);
    let pairing = signal(String::new());
    let send_invite = send.clone();
    let send_pairing = send.clone();
    let mut tabs = underline_tab_bar(p);
    for (key, label) in [
        (NetworkTab::Members, "成员与审批"),
        (NetworkTab::Invites, "入网码与访客"),
        (NetworkTab::Relay, "中继与连接"),
        (NetworkTab::VirtualNetwork, "虚拟组网"),
        (NetworkTab::Recovery, "安全与恢复"),
    ] {
        tabs = tabs.child(dynamic(move || {
            underline_tab_button(
                label,
                tab.get() == key,
                if key == NetworkTab::Members {
                    count.get()
                } else {
                    0
                },
                p,
                move || tab.set(key),
            )
            .disabled(move || key == NetworkTab::VirtualNetwork && !member.get())
        }));
    }

    // The shell owns the scroll viewport and its page insets. Bleed the
    // sticky header to its edges; leave the body in the normal scroll flow.
    let header = view()
        .sticky()
        .top(px(0.0))
        .flex_shrink_0()
        .flex_col()
        .gap(px(8.0))
        .mt(px(-18.0))
        .mx(move || {
            px(if nsh_core::element::window().width.0 < 780.0 {
                -14.0
            } else {
                -28.0
            })
        })
        .bg(p.bg_card)
        .border_b_1()
        .border_color(p.border)
        .px(px(24.0))
        .pt(px(14.0))
        .pb(px(0.0))
        .child(
            button_row()
                .justify_between()
                .child(
                    view()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            text("网络与权限")
                                .text_size(px(17.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_1),
                        )
                        .child(
                            text("管理成员设备、审批入网请求与访问权限。")
                                .text_size(px(12.5))
                                .text_color(p.text_3),
                        ),
                )
                .child(when(administrator, move || {
                    let send = send_invite.clone();
                    action_button_sm("邀请 / 分享", ButtonVariant::Primary, p, move || {
                        invite.set(true);
                        send(Action::Invite);
                    })
                })),
        )
        .child(tabs);
    let body = view()
        .flex_col()
        .min_h(px(0.0))
        .gap(px(16.0))
        .child(operation_message(state, p))
        .child(dynamic(move || match tab.get() {
            NetworkTab::Members => members(state, send.clone(), p),
            NetworkTab::Invites => timed_invites(state, send.clone(), p),
            NetworkTab::Relay => relay(state, send.clone(), p),
            NetworkTab::VirtualNetwork => virtual_network::panel(state, send.clone(), p),
            NetworkTab::Recovery => {
                let send = send.clone();
                recovery_view(state, move |action| send(action), p)
            }
        }));
    view()
        .w_full()
        .flex_col()
        .gap(px(16.0))
        .child(header)
        .child(body)
        .child(when(
            move || invite.get() && administrator.get(),
            move || {
                invitation_dialog(
                    state,
                    send_pairing.clone(),
                    qr,
                    pairing,
                    move || {
                        invite.set(false);
                        pairing.set(String::new());
                    },
                    p,
                )
            },
        ))
        .into_element()
}

fn operation_message(state: Signal<Snapshot>, p: UiPalette) -> AnyElement {
    let message = computed(move || {
        state.with(|s| {
            let tone = if s
                .last_error
                .as_ref()
                .is_some_and(|error| error.text == s.message)
            {
                Tone::Red
            } else {
                Tone::Blue
            };
            (s.message.clone(), tone)
        })
    });
    dynamic(move || {
        let (message, tone) = message.get();
        (!message.is_empty()).then(|| {
            if message == "已批准。等待对方保存入网资料。" {
                inline_note(
                    "已批准待对方保存 · 当前界面无法读取对方的落盘回执。",
                    Tone::Amber,
                    p,
                )
            } else {
                inline_note(crate::sanitize_diagnostic_text(&message), tone, p)
            }
        })
    })
}

fn can_approve(s: &Snapshot) -> bool {
    s.administrator
        && crate::devices_v3::network_available(s)
        && !s.guest_mode
        && (!s.runtime_mode.is_service_attached()
            || matches!(
                s.service_access_tier,
                Some(LocalApiAccessTier::Admin | LocalApiAccessTier::Operator)
            ))
}

fn device_management_available(s: &Snapshot) -> bool {
    crate::devices_v3::network_available(s)
        && !s.guest_mode
        && (!s.runtime_mode.is_service_attached()
            || (cfg!(windows) && s.service_access_tier == Some(LocalApiAccessTier::Admin)))
}

fn members(state: Signal<Snapshot>, send: Dispatch, p: UiPalette) -> AnyElement {
    let requests = computed(move || state.with(|s| s.requests.clone()));
    let devices = computed(move || state.with(|s| s.devices.clone()));
    let administrator = computed(move || state.with(can_approve));
    let manage = signal(None::<(String, DeviceAction)>);
    let send_approval = send.clone();
    #[cfg(feature = "host-runtime")]
    let confirmations = confirmation_panel(state, send.clone(), p);
    #[cfg(not(feature = "host-runtime"))]
    let confirmations = None::<View>;

    view()
        .flex_col()
        .gap(px(16.0))
        .child(when(administrator, move || {
            let send = send_approval.clone();
            view()
                .flex_col()
                .gap(px(8.0))
                .child(section_block_header("待审批", p))
                .child(
                    row_list(p)
                        .child(when(
                            move || requests.with(Vec::is_empty),
                            move || empty_row("暂无待审批的入网请求。", p),
                        ))
                        .child(each(
                            requests,
                            |r| (r.applicant.clone(), r.id.clone()),
                            move |request, index| {
                                pending_row(request, send.clone(), p).border_b(move || {
                                    px(if index.get() + 1 < requests.with(Vec::len) {
                                        1.0
                                    } else {
                                        0.0
                                    })
                                })
                            },
                        )),
                )
        }))
        .child(confirmations)
        .child(
            view()
                .flex_col()
                .gap(px(8.0))
                .child(section_block_header("成员设备", p))
                .child(
                    row_list(p)
                        .child(when(
                            move || devices.with(Vec::is_empty),
                            move || empty_row("暂无成员设备。成员名单就绪后将在这里显示。", p),
                        ))
                        .child(each(
                            devices,
                            |device| device.id.clone(),
                            move |device, index| {
                                member_row(state, device, manage, p).border_b(move || {
                                    px(if index.get() + 1 < devices.with(Vec::len) {
                                        1.0
                                    } else {
                                        0.0
                                    })
                                })
                            },
                        )),
                ),
        )
        .child(dynamic(move || {
            let (id, action) = manage.get()?;
            Some(manage_confirmation(
                state,
                send.clone(),
                manage,
                id,
                action,
                p,
            ))
        }))
        .into_element()
}

fn empty_row(message: &'static str, p: UiPalette) -> View {
    row_item(p, false).child(text(message).text_size(px(12.5)).text_color(p.text_2))
}

fn row_details() -> View {
    view().flex_1().min_w(px(160.0)).flex_col().gap(px(3.0))
}

fn pending_row(request: ReadSignal<PendingRequest>, send: Dispatch, p: UiPalette) -> View {
    let applicant = request.with_untracked(|r| r.applicant.clone());
    let approve = send.clone();
    row_item(p, true)
        .child(
            row_details()
                .child(
                    button_row()
                        .child(
                            text(move || {
                                request.with(|r| {
                                    r.display_name
                                        .clone()
                                        .unwrap_or_else(|| "未命名设备".into())
                                })
                            })
                            .font_weight(FontWeight::SEMIBOLD),
                        )
                        .child(badge("待审批", Tone::Blue, p)),
                )
                .child(node_id_disclosure(applicant, p))
                .child(
                    text(move || request.with(|r| format!("申请 ID：{}", r.id)))
                        .text_size(px(12.0))
                        .text_color(p.text_2),
                )
                .child(
                    text("请与申请人核对完整节点 ID。批准不会开启任何共享权限。")
                        .text_color(p.text_2)
                        .text_size(px(12.0)),
                ),
        )
        .child(
            button_row()
                .child(action_button_xs(
                    "批准加入",
                    ButtonVariant::Primary,
                    p,
                    move || {
                        request.with_untracked(|r| {
                            approve(Action::Decide(r.applicant.clone(), r.id.clone(), true))
                        })
                    },
                ))
                .child(action_button_xs(
                    "拒绝",
                    ButtonVariant::Danger,
                    p,
                    move || {
                        request.with_untracked(|r| {
                            send(Action::Decide(r.applicant.clone(), r.id.clone(), false))
                        })
                    },
                )),
        )
}

fn member_row(
    state: Signal<Snapshot>,
    device: ReadSignal<Device>,
    manage: Signal<Option<(String, DeviceAction)>>,
    p: UiPalette,
) -> View {
    let id = device.with_untracked(|d| d.id.clone());
    let manage_target = id.clone();
    let permissions = computed(move || {
        let own = device.with(|d| d.own);
        let target_admin = device.with(|d| d.administrator);
        state.with(|s| {
            (
                !own && s.administrator && device_management_available(s),
                target_admin,
            )
        })
    });
    row_item(p, true)
        .child(
            row_details()
                .child(
                    button_row()
                        .child(icon_view(UiIcon::Devices, 18.0, p.text_2))
                        .child(
                            text(move || {
                                device.with(|d| {
                                    d.display_name
                                        .clone()
                                        .unwrap_or_else(|| "未命名设备".into())
                                })
                            })
                            .font_weight(FontWeight::SEMIBOLD),
                        )
                        .child(dynamic(move || {
                            if device.with(|d| d.administrator) {
                                badge("管理员", Tone::Blue, p)
                            } else {
                                badge("普通成员", Tone::Neutral, p)
                            }
                        }))
                        .child(when(
                            move || device.with(|d| d.own),
                            move || badge("本机", Tone::Green, p),
                        )),
                )
                .child(node_id_disclosure(id, p)),
        )
        .child(dynamic(move || {
            let (can_manage, target_admin) = permissions.get();
            let role = if target_admin {
                DeviceAction::DemoteAdministrator
            } else {
                DeviceAction::AppointAdministrator
            };
            let role_id = manage_target.clone();
            let remove_id = manage_target.clone();
            can_manage.then(|| {
                button_row()
                    .child(action_button_xs(
                        management_label(role),
                        ButtonVariant::Secondary,
                        p,
                        move || manage.set(Some((role_id.clone(), role))),
                    ))
                    .child(action_button_xs(
                        "移除设备",
                        ButtonVariant::Danger,
                        p,
                        move || manage.set(Some((remove_id.clone(), DeviceAction::RemoveMember))),
                    ))
            })
        }))
}

fn manage_confirmation(
    state: Signal<Snapshot>,
    send: Dispatch,
    manage: Signal<Option<(String, DeviceAction)>>,
    id: String,
    action: DeviceAction,
    p: UiPalette,
) -> AnyElement {
    let close = move || manage.set(None);
    let title = management_label(action);
    let target = state.with_untracked(|s| s.devices.iter().find(|d| d.id == id).cloned());
    let Some(target) = target else {
        return modal_backdrop_card(title, close, p)
            .child(inline_note("该设备已不在成员名单中。", Tone::Amber, p))
            .into_element();
    };
    let was_admin = target.administrator;
    let genesis = action != DeviceAction::RemoveMember || was_admin;
    let local_sign = state.with_untracked(|s| s.holds_genesis);
    modal_backdrop_card(title, close, p)
        .child(section_header(
            target.display_name.as_deref().unwrap_or("未命名设备"),
            None,
            p,
        ))
        .child(text(grouped_node_id(&id)).font_family("Consolas, monospace"))
        .child(inline_note(
            if genesis && !local_sign {
                "先保存提案，再选择保管创世凭据的成员设备请求确认。提案保存后不会立即生效。"
            } else if genesis {
                "本次操作需要创世签名，确认仅用于此设备和此项变更。"
            } else {
                "移除将撤销此设备的成员资格和相应访问权限。"
            },
            if action == DeviceAction::RemoveMember {
                Tone::Amber
            } else {
                Tone::Neutral
            },
            p,
        ))
        .child(
            button_row()
                .child(action_button(
                    if genesis && !local_sign {
                        "保存提案"
                    } else if genesis {
                        "单次签名并执行"
                    } else {
                        "确认移除"
                    },
                    if action == DeviceAction::RemoveMember {
                        ButtonVariant::Danger
                    } else {
                        ButtonVariant::Primary
                    },
                    true,
                    move || {
                        let valid = state.with_untracked(|s| {
                            s.administrator
                                && device_management_available(s)
                                && (!genesis || s.holds_genesis == local_sign)
                                && s.devices
                                    .iter()
                                    .any(|d| !d.own && d.id == id && d.administrator == was_admin)
                        });
                        close();
                        if valid {
                            send(Action::Manage(id.clone(), action));
                        }
                    },
                    p,
                ))
                .child(action_button("取消", ButtonVariant::Ghost, true, close, p)),
        )
        .into_element()
}

#[cfg(feature = "host-runtime")]
fn confirmation_panel(state: Signal<Snapshot>, send: Dispatch, p: UiPalette) -> AnyElement {
    use crate::node::DeviceConfirmation::*;
    use miocube_types::{DigestId, NodeId};

    let inventory = computed(move || {
        state.with(|s| {
            device_management_available(s).then(|| (s.device_operations.clone(), s.devices.clone()))
        })
    });
    dynamic(move || {
        let (inventory, devices) = inventory.get()?;
        let refresh = send.clone();
        let mut panel = view().flex_col().gap(px(8.0)).child(
            button_row()
                .justify_between()
                .child(section_block_header("创世逐项确认", p))
                .child(action_button_sm(
                    "刷新待确认操作",
                    ButtonVariant::Secondary,
                    p,
                    move || {
                        refresh(Action::DeviceConfirmation(List));
                    },
                )),
        );
        let Some(entries) = inventory.as_ref().and_then(|v| v["operations"].as_array()) else {
            return Some(panel);
        };
        let mut pending = 0;
        for entry in entries {
            if entry["stage"] != "awaiting_confirmation" || entry["requires_genesis"] != true {
                continue;
            }
            let routes = &entry["confirmation_routes"];
            let proposal = &entry["operation"];
            let description = &proposal["description"];
            let (Ok(operation), Ok(action), Ok(initiator), Ok(target)) = (
                serde_json::from_value::<DigestId>(routes["operation"].clone()),
                serde_json::from_value::<DeviceAction>(description["action"].clone()),
                serde_json::from_value::<NodeId>(description["initiator"].clone()),
                serde_json::from_value::<NodeId>(description["target"].clone()),
            ) else {
                return Some(panel.child(inline_note(
                    "无法读取操作，请刷新待确认操作。",
                    Tone::Amber,
                    p,
                )));
            };
            if routes["operation"] != proposal["id"] {
                return Some(panel.child(inline_note(
                    "操作 ID 不匹配，请重新读取。",
                    Tone::Amber,
                    p,
                )));
            }
            pending += 1;
            let mut item = card(p)
                .child(section_header(management_label(action), None, p))
                .child(text(format!(
                    "发起设备：{}",
                    grouped_node_id(&initiator.to_string())
                )))
                .child(text(format!(
                    "目标设备：{}",
                    grouped_node_id(&target.to_string())
                )))
                .child(text(format!("操作 ID：{operation}")).text_color(p.text_2));
            if routes["confirm_here"] == true {
                let sign = send.clone();
                item = item.child(
                    action_button_sm(
                        "用本机凭据确认此项",
                        ButtonVariant::Primary,
                        p,
                        move || {
                            sign(Action::DeviceConfirmation(Confirm { operation }));
                        },
                    )
                    .self_start(),
                );
            }
            let candidates = |name: &str| {
                serde_json::from_value::<Vec<NodeId>>(routes[name].clone()).unwrap_or_default()
            };
            let request = candidates("request");
            let collect = candidates("collect");
            if !request.is_empty() || !collect.is_empty() {
                item = item.child(
                    text("请选择保管创世凭据的设备。列出的成员不一定持有凭据。")
                        .text_color(p.text_2),
                );
            }
            for device in devices.iter().filter(|d| !d.own) {
                let Ok(peer) = device.id.parse::<NodeId>() else {
                    continue;
                };
                if !request.contains(&peer) && !collect.contains(&peer) {
                    continue;
                }
                let ask = send.clone();
                let fetch = send.clone();
                item = item.child(
                    button_row()
                        .child(text(format!(
                            "{} · {}",
                            device_name(device),
                            short_node_id(&device.id)
                        )))
                        .child(request.contains(&peer).then(|| {
                            action_button_xs(
                                "请求确认",
                                ButtonVariant::Secondary,
                                p,
                                move || {
                                    ask(Action::DeviceConfirmation(Request { operation, peer }));
                                },
                            )
                        }))
                        .child(collect.contains(&peer).then(|| {
                            action_button_xs("取回结果", ButtonVariant::Ghost, p, move || {
                                fetch(Action::DeviceConfirmation(Collect { operation, peer }));
                            })
                        })),
                );
            }
            panel = panel.child(item);
        }
        Some(panel.child((pending == 0).then(|| empty_row("暂无待确认操作。", p))))
    })
}

fn management_label(action: DeviceAction) -> &'static str {
    match action {
        DeviceAction::AppointAdministrator => "任命为管理员",
        DeviceAction::DemoteAdministrator => "降为普通成员",
        DeviceAction::RemoveMember => "移除设备",
        DeviceAction::Leave => "退出私有网",
    }
}

pub(super) fn invitation_dialog(
    state: Signal<Snapshot>,
    send: Dispatch,
    qr: QrCallbacks,
    pairing: Signal<String>,
    close: impl Fn() + 'static,
    p: UiPalette,
) -> AnyElement {
    let code = computed(move || state.with(|s| s.code.clone()));
    let error = signal(String::new());
    modal_backdrop_card("邀请 / 分享", close, p)
        .child(text("让新设备扫描二维码，或把完整邀请链接发给对方。"))
        .child(dynamic(move || {
            let code = code.get();
            if code.is_empty() {
                inline_note("本机尚未提供邀请链接。", Tone::Neutral, p)
            } else {
                invitation_code(&code, "复制完整邀请链接", qr, p)
            }
        }))
        .child(section_header("向出示配对码的设备发送邀请", None, p))
        .child(text(
            "未收到保存确认时，可用同一配对码重试。配对已结束时，请在新设备上继续已保存的配置。",
        ))
        .child(text_field(
            "配对信息",
            "粘贴新设备显示的完整配对码",
            pairing,
            p,
        ))
        .child(
            button_row()
                .child(action_button(
                    "粘贴配对码",
                    ButtonVariant::Secondary,
                    true,
                    move || {
                        spawn(async move {
                            pairing.set(clipboard_text().await);
                        });
                    },
                    p,
                ))
                .child(
                    qr.decode
                        .map(|decode| load_qr_button(pairing, error, decode, "miocube://pair/", p)),
                )
                .child(camera_button(error, p)),
        )
        .child(dynamic(move || {
            let error = error.get();
            (!error.is_empty()).then(|| inline_note(error, Tone::Red, p))
        }))
        .child(dynamic(move || {
            let send = send.clone();
            action_button(
                "向这个设备发送邀请",
                ButtonVariant::Primary,
                !pairing.with(|payload| payload.trim().is_empty()),
                move || {
                    let code = received_link(&pairing.get_untracked());
                    send(Action::Deliver(code));
                },
                p,
            )
            .self_start()
        }))
        .child(operation_message(state, p))
        .into_element()
}

fn timed_invites(state: Signal<Snapshot>, send: Dispatch, p: UiPalette) -> AnyElement {
    let features = computed(move || state.with(|s| s.host_features.clone()));
    let precodes = computed(move || state.with(|s| s.precodes.clone()));
    let guests = computed(move || features.with(|f| f.as_ref().and_then(|f| f.guests.clone())));
    let open = signal(None::<bool>); // true: precode; false: guest
    let now = signal(now_ms());
    let guest_time = signal(now_ms());
    set_interval(Duration::from_secs(30), move || now.set(now_ms()));
    set_interval(Duration::from_secs(1), move || guest_time.set(now_ms()));
    let revoke_precode = send.clone();
    let revoke_guest = send.clone();

    view()
        .flex_col()
        .gap(px(16.0))
        .child(one_shot_banner(state, send.clone(), p))
        .child(
            view()
                .flex_col()
                .gap(px(8.0))
                .child(
                    button_row()
                        .justify_between()
                        .child(section_block_header("免审批入网码", p))
                        .child(when(
                            move || {
                                precodes.with(Option::is_some) && state.with(|s| s.administrator)
                            },
                            move || {
                                action_button_sm(
                                    "创建入网码",
                                    ButtonVariant::Primary,
                                    p,
                                    move || open.set(Some(true)),
                                )
                                .self_start()
                            },
                        )),
                )
                .child(
                    row_list(p)
                        .child(dynamic(move || {
                            precodes.with(|list| match list {
                                None => Some(empty_row("本机尚未提供入网码信息。", p)),
                                Some(list) if list.is_empty() => Some(empty_row("暂无入网码。", p)),
                                _ => None,
                            })
                        }))
                        .child(each(
                            move || precodes.get().as_deref().cloned().unwrap_or_default(),
                            |c| c.id,
                            move |code, index| {
                                precode_row(
                                    state,
                                    code,
                                    now,
                                    revoke_precode.clone(),
                                    move || {
                                        index.get() + 1
                                            < precodes.with(|v| v.as_deref().map_or(0, Vec::len))
                                    },
                                    p,
                                )
                            },
                        )),
                ),
        )
        .child(
            view()
                .flex_col()
                .gap(px(8.0))
                .child(
                    button_row()
                        .justify_between()
                        .child(section_block_header("限时访客分享", p))
                        .child(when(
                            move || guests.with(Option::is_some),
                            move || {
                                action_button_sm(
                                    "创建访客链接",
                                    ButtonVariant::Secondary,
                                    p,
                                    move || open.set(Some(false)),
                                )
                                .self_start()
                            },
                        )),
                )
                .child(
                    row_list(p)
                        .child(dynamic(move || {
                            guests.with(|list| match list {
                                None => Some(empty_row("本机尚未提供访客信息。", p)),
                                Some(list) if list.is_empty() => {
                                    Some(empty_row("暂无限时访客链接。", p))
                                }
                                _ => None,
                            })
                        }))
                        .child(each(
                            move || guests.get().unwrap_or_default(),
                            |g| g.id,
                            move |guest, index| {
                                guest_row(
                                    guest,
                                    guest_time,
                                    revoke_guest.clone(),
                                    move || {
                                        index.get() + 1
                                            < guests.with(|v| v.as_ref().map_or(0, Vec::len))
                                    },
                                    p,
                                )
                            },
                        )),
                ),
        )
        .child(dynamic(move || {
            let precode = open.get()?;
            let close = move || open.set(None);
            let dispatch = send.clone();
            Some(if precode {
                modal_backdrop_card("创建免审批入网码", close, p)
                    .child(precode_form(state, dispatch, close, p))
                    .into_element()
            } else {
                modal_backdrop_card("创建访客链接", close, p)
                    .child(guest_form(state, dispatch, close, p))
                    .into_element()
            })
        }))
        .into_element()
}

fn precode_row(
    state: Signal<Snapshot>,
    code: ReadSignal<PrecodeSummary>,
    now: Signal<u64>,
    send: Dispatch,
    has_border: impl Fn() -> bool + 'static,
    p: UiPalette,
) -> AnyElement {
    let own =
        computed(move || state.with(|s| s.devices.iter().find(|d| d.own).map(|d| d.id.clone())));
    dynamic(move || {
        let code = code.get();
        let latest = now.get();
        let status = match code.state {
            PrecodeState::Active if code.expires_at_unix_ms <= latest => PrecodeState::Expired,
            status => status,
        };
        let (label, tone) = match status {
            PrecodeState::Active => ("生效中", Tone::Green),
            PrecodeState::Revoked => ("已吊销", Tone::Red),
            PrecodeState::Expired => ("已过期", Tone::Neutral),
            PrecodeState::Exhausted => ("次数已用尽", Tone::Neutral),
            PrecodeState::Stopped => ("已停用", Tone::Amber),
        };
        let uses = match (code.count_trusted, code.saved_uses, code.max_uses) {
            (true, Some(used), Some(max)) => format!("已用 {used}/{max} 次"),
            (true, Some(used), None) => format!("已用 {used} 次 · 不限次数"),
            _ => "用量不可确认".into(),
        };
        let redeemer = code.redeemer.to_string();
        let can_revoke = status == PrecodeState::Active
            && own.with(|id| id.as_ref() == Some(&redeemer))
            && state.with(|s| s.administrator);
        let send = send.clone();
        row_item(p, has_border())
            .child(
                row_details()
                    .child(
                        button_row()
                            .child(
                                text(masked_label(&code.id.to_string()))
                                    .font_family("Consolas, monospace"),
                            )
                            .child(badge(label, tone, p))
                            .child(code.note.as_deref().map(|note| text(note.to_owned()))),
                    )
                    .child(
                        text(format!(
                            "核销节点：{} · {} · {}",
                            short_node_id(&redeemer),
                            uses,
                            remaining(code.expires_at_unix_ms, latest)
                        ))
                        .text_size(px(12.0))
                        .text_color(p.text_2),
                    ),
            )
            .child(can_revoke.then(|| {
                action_button_xs("吊销", ButtonVariant::Danger, p, move || {
                    send(Action::RevokePrecode { id: code.id })
                })
                .self_start()
            }))
    })
}

fn guest_row(
    guest: ReadSignal<GuestSummary>,
    now: Signal<u64>,
    send: Dispatch,
    has_border: impl Fn() -> bool + 'static,
    p: UiPalette,
) -> AnyElement {
    dynamic(move || {
        let guest = guest.get();
        let latest = now.get();
        let expired = guest.expires_at_unix_ms <= latest;
        let (label, tone) = if guest.ended {
            ("已结束", Tone::Neutral)
        } else if expired {
            ("已过期", Tone::Neutral)
        } else if guest.active {
            ("生效中", Tone::Green)
        } else if guest.node.is_none() {
            ("待绑定设备", Tone::Blue)
        } else {
            ("已绑定 · 未生效", Tone::Amber)
        };
        let send = send.clone();
        row_item(p, has_border())
            .child(
                row_details()
                    .child(
                        button_row()
                            .child(
                                text(guest.alias.as_deref().unwrap_or("访客").to_owned())
                                    .font_weight(FontWeight::SEMIBOLD),
                            )
                            .child(badge(label, tone, p)),
                    )
                    .child(
                        text(format!(
                            "{} · {} · 提供设备：{} · {}",
                            masked_label(&guest.id.to_string()),
                            service_label(guest.service),
                            short_node_id(&guest.provider.to_string()),
                            remaining(guest.expires_at_unix_ms, latest),
                        ))
                        .text_size(px(12.0))
                        .text_color(p.text_2),
                    )
                    .child(guest.node.map(|node| {
                        text(format!("访客设备：{}", short_node_id(&node.to_string())))
                            .text_color(p.text_2)
                    })),
            )
            .child((!expired && !guest.ended).then(|| {
                action_button_xs("立即撤销", ButtonVariant::Danger, p, move || {
                    if now_ms() < guest.expires_at_unix_ms {
                        send(Action::RevokeGuest { id: guest.id });
                    }
                })
                .self_start()
            }))
    })
}

fn precode_form(
    state: Signal<Snapshot>,
    send: Dispatch,
    close: impl Fn() + Copy + 'static,
    p: UiPalette,
) -> View {
    let note = signal(String::new());
    let ttl = signal(86_400_u64);
    let uses = signal(1_u32);
    view()
        .flex_col()
        .gap(px(12.0))
        .child(text(
            "凭码可免现场审批加入。该码只能由本机核销，使用后不会自动开启共享。",
        ))
        .child(local_target(state, "指定核销设备", p))
        .child(text_field("备注（可选）", "例如：周五接入新设备", note, p))
        .child(section_header("有效期", None, p))
        .child(options(
            ttl,
            [(3_600, "1 小时"), (86_400, "24 小时"), (604_800, "7 天")],
            p,
        ))
        .child(section_header("使用次数", None, p))
        .child(options(uses, [(1, "单次（推荐）"), (5, "限 5 次")], p))
        .child(
            button_row()
                .child(action_button(
                    "创建入网码",
                    ButtonVariant::Primary,
                    true,
                    move || {
                        if state.with_untracked(|s| s.administrator && s.precodes.is_some()) {
                            let note = note.get_untracked().trim().to_owned();
                            send(Action::CreatePrecode {
                                note: (!note.is_empty()).then_some(note),
                                ttl_secs: ttl.get_untracked(),
                                max_uses: uses.get_untracked(),
                            });
                        }
                        close();
                    },
                    p,
                ))
                .child(action_button("取消", ButtonVariant::Ghost, true, close, p)),
        )
}

fn guest_form(
    state: Signal<Snapshot>,
    send: Dispatch,
    close: impl Fn() + Copy + 'static,
    p: UiPalette,
) -> View {
    let alias = signal(String::new());
    let service = signal(None::<AclService>);
    let ttl = signal(1_800_u64);
    let services = computed(move || {
        state.with(|s| {
            s.host_features
                .as_ref()
                .map(guest_services)
                .unwrap_or_default()
        })
    });
    view()
        .flex_col()
        .gap(px(12.0))
        .child(inline_note(
            "链接只授权访问本机的一项服务，且该服务的授权规则必须允许访客。访客打开链接后才绑定设备。",
            Tone::Blue,
            p,
        ))
        .child(local_target(state, "服务提供设备", p))
        .child(text_field("访客备注（可选）", "例如：临时协作", alias, p))
        .child(section_header("可分享服务", None, p))
        .child(dynamic(move || {
            let mut list = button_row();
            for choice in services.get() {
                list = list.child(tab_button(
                    service_label(choice),
                    service.get() == Some(choice),
                    None,
                    move || service.set(Some(choice)),
                    p,
                ));
            }
            list.child(
                services
                    .with(Vec::is_empty)
                    .then(|| text("本机暂无已开启且支持访客的服务。").text_color(p.text_2)),
            )
        }))
        .child(section_header("有效期", None, p))
        .child(options(
            ttl,
            [(1_800, "30 分钟"), (7_200, "2 小时"), (86_400, "24 小时")],
            p,
        ))
        .child(
            button_row()
                .child(dynamic(move || {
                    let permitted = service
                        .get()
                        .is_some_and(|choice| services.with(|list| list.contains(&choice)));
                    let send = send.clone();
                    action_button(
                        "生成访客链接",
                        ButtonVariant::Primary,
                        permitted,
                        move || {
                            if let Some(service) = service.get_untracked()
                                && services.with_untracked(|list| list.contains(&service))
                            {
                                let alias = alias.get_untracked().trim().to_owned();
                                send(Action::CreateGuest {
                                    alias: (!alias.is_empty()).then_some(alias),
                                    service,
                                    ttl_secs: ttl.get_untracked(),
                                });
                                close();
                            }
                        },
                        p,
                    )
                }))
                .child(action_button("取消", ButtonVariant::Ghost, true, close, p)),
        )
}

fn local_target(state: Signal<Snapshot>, label: &'static str, p: UiPalette) -> Text {
    text(move || {
        state.with(|snapshot| {
            let local = snapshot.devices.iter().find(|device| device.own);
            match local {
                Some(device) => {
                    let name = device.display_name.as_deref().unwrap_or("本机");
                    format!("{label}：{name} · {}", short_node_id(&device.id))
                }
                None => format!("{label}：本机"),
            }
        })
    })
    .text_color(p.text_2)
}

fn guest_services(features: &HostFeaturesSnapshot) -> Vec<AclService> {
    features
        .local_acl
        .as_ref()
        .into_iter()
        .flat_map(|acl| &acl.services)
        .filter(|entry| {
            // Same single-service scopes as the native guest invitation model.
            entry.supported
                && entry.enabled
                && match entry.service {
                    AclService::Files
                    | AclService::Clipboard
                    | AclService::TcpForward
                    | AclService::UdpForward
                    | AclService::Web
                    | AclService::Terminal => true,
                    AclService::DesktopInput
                    | AclService::DesktopStream
                    | AclService::Notifications => false,
                }
        })
        .map(|entry| entry.service)
        .collect()
}

fn service_label(service: AclService) -> &'static str {
    match service {
        AclService::Files => "文件",
        AclService::Clipboard => "剪贴板",
        AclService::TcpForward => "TCP 转发",
        AclService::UdpForward => "UDP 转发",
        AclService::Web => "Web 服务",
        AclService::Terminal => "终端",
        AclService::DesktopInput => "键鼠共享",
        AclService::DesktopStream => "桌面串流",
        AclService::Notifications => "通知同步",
    }
}

fn options<T: Copy + PartialEq + 'static>(
    selection: Signal<T>,
    choices: impl IntoIterator<Item = (T, &'static str)>,
    p: UiPalette,
) -> View {
    let mut row = button_row();
    for (key, label) in choices {
        row = row.child(dynamic(move || {
            tab_button(
                label,
                selection.get() == key,
                None,
                move || selection.set(key),
                p,
            )
        }));
    }
    row
}

fn one_shot_banner(state: Signal<Snapshot>, send: Dispatch, p: UiPalette) -> AnyElement {
    let receipt = computed(move || state.with(|s| s.one_shot_secret.clone()));
    dynamic(move || {
        let receipt = receipt.get()?;
        let secret = Rc::new(RefCell::new(Some(receipt.take()?)));
        let open = signal(true);
        let send = send.clone();
        let (title, copy_label) = match receipt.kind {
            OneShotSecretKind::Precode => ("入网码已创建", "复制入网码"),
            OneShotSecretKind::Guest => ("访客链接已创建", "复制访客链接"),
        };
        Some(when(
            move || open.get(),
            move || {
                let send = send.clone();
                let copy = secret.clone();
                let dismiss = secret.clone();
                let copied = signal(None::<Result<(), &'static str>>);
                card(p)
                    .border_color(p.accent_border)
                    .bg(p.accent_soft)
                    .child(section_header(title, None, p))
                    .child(
                        text("完整内容只能在此处复制。请仅发送给需要访问的人。")
                            .text_color(p.text_2),
                    )
                    .child(
                        button_row()
                            .child(dynamic(move || {
                                let secret = copy.clone();
                                action_button_sm(
                                    if copied.get() == Some(Ok(())) {
                                        "已复制 · 再次复制"
                                    } else {
                                        copy_label
                                    },
                                    ButtonVariant::Primary,
                                    p,
                                    move || {
                                        if let Some(secret) = secret.borrow().as_ref() {
                                            copied
                                                .set(Some(copy_local_only_secret(secret.as_str())));
                                        }
                                    },
                                )
                            }))
                            .child(action_button_sm(
                                "收起",
                                ButtonVariant::Ghost,
                                p,
                                move || {
                                    drop(dismiss.borrow_mut().take());
                                    open.set(false);
                                    send(Action::ClearOneShotSecret);
                                },
                            )),
                    )
                    .child(dynamic(move || {
                        copied
                            .get()
                            .and_then(Result::err)
                            .map(|error| inline_note(error, Tone::Red, p))
                    }))
            },
        ))
    })
}

fn masked_label(id: &str) -> String {
    format!("{}…", id.chars().take(6).collect::<String>())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_millis() as u64)
}

fn remaining(until: u64, now: u64) -> String {
    let mins = until.saturating_sub(now).div_ceil(60_000);
    match mins {
        0 => "已到期".into(),
        1..=59 => format!("剩余 {mins} 分钟"),
        _ => format!("剩余 {} 小时 {} 分钟", mins / 60, mins % 60),
    }
}

fn relay(state: Signal<Snapshot>, send: Dispatch, p: UiPalette) -> AnyElement {
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    let control = {
        use nsh_base::switch;
        // The Stage 0 link model exposes relay state only through its
        // existing diagnostic projection; the final field is not peer text.
        let status = computed(move || {
            state.with(|s| {
                let line = s.links.diagnostic(&s.devices).link_line;
                match line.rsplit_once(" · ").map(|(_, tail)| tail) {
                    Some("中继开") => Some(Some(true)),
                    Some("中继关") => Some(Some(false)),
                    Some("中继禁用") => Some(None),
                    _ => None,
                }
            })
        });
        dynamic(move || match status.get() {
            Some(Some(enabled)) => {
                let send = send.clone();
                switch()
                    .checked(enabled)
                    .accessibility_label(Some(SharedString::from("成员数据中继")))
                    .on_change(move |next: &bool| send(Action::MemberDataRelayEnabled(*next)))
                    .self_start()
                    .track_style(|s| {
                        s.w(px(36.0))
                            .h(px(20.0))
                            .p(px(2.0))
                            .rounded_full()
                            .bg(p.dot_offline)
                            .checked(|s| s.bg(p.accent))
                    })
                    .thumb_style(|s| {
                        s.size(px(16.0))
                            .rounded_full()
                            .bg(rgb(0xffffff))
                            .checked(|s| s.translate_x(px(16.0)))
                    })
                    .into_element()
            }
            Some(None) => {
                inline_note("本机资源设置已禁用成员数据中继。", Tone::Neutral, p).into_element()
            }
            None => inline_note("成员数据中继状态尚未就绪。", Tone::Neutral, p).into_element(),
        })
    };
    #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
    let control = {
        let _ = (state, send);
        inline_note("当前宿主未提供成员数据中继控制。", Tone::Neutral, p)
    };

    row_list(p).child(row_item(p, false)
        .child(row_details()
            .child(text("成员数据中继").font_weight(FontWeight::MEDIUM))
            .child(text("直连不可用时，可通过中继连接成员设备。关闭后，依赖中继的设备可能无法连接。")
                .text_size(px(12.0)).text_color(p.text_2)))
        .child(control))
        .into_element()
}

pub(crate) mod virtual_network {
    use super::*;
    use crate::{
        node::virtual_network_key,
        ui_kit::{kv_grid, kv_grid_cell, row_kv, row_sub_item},
    };
    use miocube_types::{
        VerifyingKeyId,
        virtual_network::{
            LocalVipConflict, LocalVipConflicts, OverlayProbeState, SubnetAcceptMode,
            SubnetApprovalAction, SubnetOfferApproval, SubnetOfferDto, SubnetRouteBlockReason,
            SubnetRouteViewDto, VirtualNetworkAclSnapshotDto, VirtualNetworkProto,
            VirtualNetworkRuleEffect, VirtualNetworkSelectorDto, VirtualNetworkStatusDto,
        },
    };

    #[cfg(not(target_os = "android"))]
    use crate::device_detail_v3::copy_virtual_address;
    #[cfg(any(target_os = "android", test))]
    use miocube_types::virtual_network::{
        SubnetRouteInstallability, VirtualNetworkRuntimeDto, VpnAuthorizationState,
    };

    #[cfg(any(target_os = "android", test))]
    pub(crate) const VPN_REAUTHORIZE: &str = "系统已撤销 VPN 授权，点此重新授权";

    #[cfg(any(target_os = "android", test))]
    pub(crate) fn android_vpn_display(
        runtime: Option<&VirtualNetworkRuntimeDto>,
        status: &VirtualNetworkStatusDto,
    ) -> (bool, Option<&'static str>, Option<String>) {
        let running = runtime.is_some_and(|runtime| runtime.running);
        let revoked = runtime
            .is_some_and(|runtime| runtime.authorization_state == VpnAuthorizationState::Revoked);
        let interface = running.then(|| {
            status
                .interface_name
                .clone()
                .unwrap_or_else(|| "接口标识待确认".into())
        });
        (running, revoked.then_some(VPN_REAUTHORIZE), interface)
    }

    #[cfg(any(target_os = "android", test))]
    pub(crate) fn android_install_label(state: &SubnetRouteInstallability) -> (&'static str, Tone) {
        use SubnetRouteBlockReason as Reason;
        use SubnetRouteInstallability::*;
        match state {
            NotAccepted => ("未接受 · 尚未安装", Tone::Neutral),
            PolicyBlocked(reason) => (
                match reason {
                    Reason::ApprovalConflict => "策略阻止 · 批准冲突",
                    Reason::NotApproved => "策略阻止 · 待管理员审批",
                    Reason::LocalOverlap => "策略阻止 · 本地网段重叠",
                    Reason::RemoteOverlap => "策略阻止 · 远端网段重叠",
                    Reason::PoolOverlap => "策略阻止 · 与虚拟地址池重叠",
                    Reason::SiteIdCollision => "策略阻止 · 站点 ID 冲突",
                    Reason::Via6PrefixUnavailable => "策略阻止 · 缺少可用 4via6 前缀",
                    Reason::PhysicalPrecedenceUnavailable => "策略阻止 · 无法保证物理网段优先",
                    Reason::UnsupportedPlatform => "策略阻止 · 当前宿主不支持",
                    Reason::Disabled => "策略阻止 · 路由未启用",
                },
                Tone::Amber,
            ),
            Disabled => ("未安装 · 虚拟组网已关闭", Tone::Neutral),
            Revoked => ("未安装 · VPN 授权已撤销", Tone::Amber),
            PoolConflict => ("未安装 · 虚拟地址池冲突", Tone::Amber),
            MissingLocalIpv4 => ("未安装 · 缺少本机 IPv4 虚拟地址", Tone::Amber),
            MissingLocalIpv6 => ("未安装 · 缺少本机 IPv6 虚拟地址", Tone::Amber),
            TunNotReady => ("未安装 · 虚拟网卡尚未就绪", Tone::Amber),
            Installed => ("生效中", Tone::Green),
        }
    }

    #[cfg(target_os = "android")]
    fn copy_virtual_address(family: &'static str, address: String, p: UiPalette) -> View {
        view()
            .flex_col()
            .items_start()
            .min_w(px(0.0))
            .max_w(relative(1.0))
            .child(text(family).text_color(p.text_2))
            .child(
                text(address.clone())
                    .font_family("monospace")
                    .max_w(relative(1.0)),
            )
            .child(action_button_xs(
                "复制",
                ButtonVariant::Ghost,
                p,
                move || { let _ = nsh_core::element::set_clipboard_text(address.clone()); },
            ))
    }

    pub(super) fn panel(state: Signal<Snapshot>, send: Dispatch, p: UiPalette) -> AnyElement {
        let stale = computed(move || state.with(|s| s.virtual_network_stale));
        let availability = computed(move || {
            state.with(|snapshot| {
                (
                    snapshot.guest_mode,
                    snapshot.virtual_network_member().is_ok(),
                    snapshot.virtual_network.is_some(),
                )
            })
        });
        #[cfg(target_os = "android")]
        let revoked = computed(move || {
            state.with(|snapshot| {
                snapshot
                    .virtual_network_runtime
                    .as_ref()
                    .is_some_and(|runtime| {
                        runtime.authorization_state == VpnAuthorizationState::Revoked
                    })
            })
        });
        dynamic(move || {
            let (guest, available, loaded) = availability.get();
            if guest {
                return card(p)
                    .child(section_header("虚拟组网", None, p))
                    .child(inline_note(
                        "访客模式不可用。虚拟组网仅向网络成员开放。",
                        Tone::Amber,
                        p,
                    ));
            }
            if !available || !loaded {
                let refresh = send.clone();
                let retry = send.clone();
                #[cfg(target_os = "android")]
                let authorization = (available && revoked.get()).then(|| {
                    let reauthorize = send.clone();
                    let disable = send.clone();
                    button_row()
                        .child(action_button_sm(
                            VPN_REAUTHORIZE,
                            ButtonVariant::Primary,
                            p,
                            move || reauthorize(Action::SetVirtualNetworkEnabled(true)),
                        ))
                        .child(action_button_sm(
                            "关闭虚拟组网",
                            ButtonVariant::Secondary,
                            p,
                            move || disable(Action::SetVirtualNetworkEnabled(false)),
                        ))
                });
                #[cfg(not(target_os = "android"))]
                let authorization = None::<View>;
                return card(p)
                    .child(authorization)
                    .child(empty_state(
                        "尚未读取虚拟组网状态",
                        "请在节点联网后刷新。",
                        p,
                    ))
                    .child(dynamic(move || {
                        if stale.get() {
                            stale_notice("虚拟组网状态读取失败。", retry.clone(), available, p)
                        } else {
                            button_row().child(
                                action_button_sm("刷新状态", ButtonVariant::Secondary, p, {
                                    let refresh = refresh.clone();
                                    move || refresh(Action::RefreshVirtualNetwork)
                                })
                                .disabled(!available),
                            )
                        }
                    }));
            }
            let retry = send.clone();
            view()
                .flex_col()
                .gap(px(16.0))
                .child(when(stale, move || {
                    stale_notice("虚拟组网状态已过期，刷新后可修改。", retry.clone(), true, p)
                }))
                .child(dynamic(move || {
                    state.with(|snapshot| {
                        let status = snapshot.virtual_network.as_ref()?;
                        #[cfg(target_os = "android")]
                        let (running, reauthorize, interface) =
                            android_vpn_display(snapshot.virtual_network_runtime.as_ref(), status);
                        #[cfg(target_os = "android")]
                        let revoked = reauthorize.is_some();
                        #[cfg(not(target_os = "android"))]
                        let (running, revoked, interface) =
                            (status.running, false, status.interface_name.clone());
                        let tun = if revoked {
                            "VPN 授权已撤销"
                        } else if !status.supported {
                            "当前宿主不可用"
                        } else if running {
                            "运行中"
                        } else if status.enabled {
                            "已启用 · 尚未运行"
                        } else {
                            "未启用"
                        };
                        #[cfg(target_os = "android")]
                        let routes = status
                            .routes
                            .iter()
                            .filter(|route| {
                                snapshot
                                    .virtual_network_runtime
                                    .as_ref()
                                    .and_then(|runtime| runtime.routes.get(&route.route_id))
                                    == Some(&SubnetRouteInstallability::Installed)
                            })
                            .count();
                        #[cfg(not(target_os = "android"))]
                        let routes = status.routes.iter().filter(|route| route.installed).count();
                        Some(
                            kv_grid(p)
                                .when(cfg!(target_os = "android"), |grid| grid.flex_col())
                                .child(kv_grid_cell("TUN 虚拟网卡", tun, interface, p))
                                .child(
                                    kv_grid_cell(
                                        "本机虚拟地址",
                                        status
                                            .local_ipv4
                                            .as_deref()
                                            .or(status.local_ipv6.as_deref())
                                            .unwrap_or("未分配"),
                                        status.local_ipv4.as_ref().and(status.local_ipv6.clone()),
                                        p,
                                    )
                                    .child(
                                        status.local_conflict_unresolved.then(|| {
                                            badge("地址冲突", Tone::Amber, p).self_start()
                                        }),
                                    ),
                                )
                                .child(kv_grid_cell(
                                    "路由与 ACL 策略",
                                    format!("{routes} / {} 条路由生效", status.routes.len()),
                                    Some("默认拒绝 · L1 与 L3 分别授权".into()),
                                    p,
                                )),
                        )
                    })
                }))
                .child(virtual_adapter_card(state, send.clone(), p))
                .child(subnet_routes_card(state, send.clone(), p))
                .child(virtual_acl_card(state, send.clone(), p))
        })
        .into_element()
    }

    fn stale_notice(message: &'static str, send: Dispatch, available: bool, p: UiPalette) -> View {
        crate::ui_kit::knock_bar(Tone::Amber, p)
            .child(text(message).text_size(px(12.5)).text_color(p.text_2))
            .child(
                action_button_xs("重试刷新", ButtonVariant::Secondary, p, move || {
                    send(Action::RefreshVirtualNetwork)
                })
                .disabled(!available),
            )
    }

    fn overlay_probe(status: &VirtualNetworkStatusDto, p: UiPalette) -> View {
        let warnings = &status.pool_overlay_warnings;
        let (heading, tone) = match &status.overlay_probe_state {
            OverlayProbeState::Checked if warnings.is_empty() => (
                "宿主网段重叠探测：已检查，无已知冲突".to_owned(),
                Tone::Green,
            ),
            OverlayProbeState::Checked => ("宿主网段重叠探测：地址池重叠".to_owned(), Tone::Amber),
            OverlayProbeState::Unavailable { reason } => {
                (format!("宿主网段重叠探测：未完成（{reason}）"), Tone::Amber)
            }
        };
        let message = if warnings.is_empty() {
            heading
        } else {
            format!(
                "{heading}\n{}\n请管理员将发生重叠的 IPv4 或 IPv6 地址池 CIDR 调整为不重叠的网段。",
                warnings.join("\n")
            )
        };
        inline_note(message, tone, p)
    }

    #[derive(Clone, PartialEq)]
    struct AdapterStatus {
        supported: bool,
        enabled: bool,
        running: bool,
        #[cfg(target_os = "android")]
        reauthorize: Option<&'static str>,
        reason: Option<String>,
        interface: Option<String>,
        mtu: u16,
        pool: miocube_types::virtual_network::VirtualNetworkPoolDto,
        ipv4: Option<String>,
        ipv6: Option<String>,
        conflicts: LocalVipConflicts,
        can_claim: bool,
        can_manage_local: bool,
        service: bool,
        stale: bool,
    }

    fn virtual_adapter_card(state: Signal<Snapshot>, send: Dispatch, p: UiPalette) -> View {
        let expanded = signal(false);
        let status = computed(move || {
            state.with(|snapshot| {
                let status = snapshot.virtual_network.as_ref()?;
                #[cfg(target_os = "android")]
                let (running, reauthorize, interface) =
                    android_vpn_display(snapshot.virtual_network_runtime.as_ref(), status);
                #[cfg(not(target_os = "android"))]
                let (running, interface) = (status.running, status.interface_name.clone());
                Some(AdapterStatus {
                    supported: status.supported,
                    enabled: status.enabled,
                    running,
                    #[cfg(target_os = "android")]
                    reauthorize,
                    reason: status.unsupported_reason.clone(),
                    interface,
                    mtu: status.mtu,
                    pool: status.pool.clone(),
                    ipv4: status.local_ipv4.clone(),
                    ipv6: status.local_ipv6.clone(),
                    conflicts: status.local_conflicts,
                    can_claim: status.can_claim_conflict_ip(),
                    can_manage_local: status.can_manage_local,
                    service: snapshot.runtime_mode.is_service_attached(),
                    stale: snapshot.virtual_network_stale,
                })
            })
        });
        let can_manage_pool = computed(move || {
            state.with(|snapshot| {
                snapshot
                    .virtual_network
                    .as_ref()
                    .is_some_and(|status| status.can_manage_pool)
            })
        });
        let adapter_send = send.clone();
        view()
            .flex_col()
            .gap(px(8.0))
            .child(section_block_header("本机虚拟网卡与地址池", p))
            .child(
                row_list(p)
                    .child(dynamic(move || {
                        status
                            .get()
                            .map(|status| adapter_status_view(status, adapter_send.clone(), p))
                    }))
                    .child(dynamic(move || {
                        state.with(|s| {
                            s.virtual_network
                                .as_ref()
                                .map(|status| overlay_probe(status, p))
                        })
                    }))
                    .child(peer_addresses(state, p))
                    .child(when(can_manage_pool, move || {
                        let send = send.clone();
                        view()
                            .flex_col()
                            .child(dynamic(move || {
                                row_item(p, false).child(action_button_sm(
                                    if expanded.get() {
                                        "收起地址池设置"
                                    } else {
                                        "修改地址池（仅网络管理员）"
                                    },
                                    ButtonVariant::Ghost,
                                    p,
                                    move || expanded.update(|open| *open = !*open),
                                ))
                            }))
                            .child(when(expanded, move || {
                                let current = state.with_untracked(|snapshot| {
                                    snapshot
                                        .virtual_network
                                        .as_ref()
                                        .map(|status| status.pool.ipv4_cidr.clone())
                                });
                                pool_editor(current.unwrap_or_default(), state, send.clone(), p)
                            }))
                    })),
            )
    }

    fn peer_addresses(state: Signal<Snapshot>, p: UiPalette) -> AnyElement {
        let expanded = signal(false);
        dynamic(move || {
            state.with(|s| {
                let peers = &s.virtual_network.as_ref()?.peers;
                if peers.is_empty() {
                    return None;
                }
                let mut list = view()
                    .flex_col()
                    .child(row_item(p, false).child(action_button_xs(
                        format!(
                            "{}成员虚拟地址（{}）",
                            if expanded.get() { "收起" } else { "查看" },
                            peers.len()
                        ),
                        ButtonVariant::Ghost,
                        p,
                        move || expanded.update(|open| *open = !*open),
                    )));
                if expanded.get() {
                    for peer in peers {
                        list =
                            list.child(
                                row_item(p, true)
                                    .child(text(provider_label(&s.devices, peer.peer)))
                                    .child(
                                        button_row()
                                            .child(peer.ipv4.as_ref().map(|ip| {
                                                copy_virtual_address("IPv4", ip.clone(), p)
                                            }))
                                            .child(peer.ipv6.as_ref().map(|ip| {
                                                copy_virtual_address("IPv6", ip.clone(), p)
                                            }))
                                            .child(
                                                (peer.ipv4.is_none() && peer.ipv6.is_none())
                                                    .then(|| text("未分配").text_color(p.text_2)),
                                            )
                                            .child(
                                                peer.conflict_unresolved
                                                    .then(|| badge("地址冲突", Tone::Amber, p)),
                                            ),
                                    ),
                            );
                    }
                }
                Some(list)
            })
        })
    }

    fn adapter_status_view(status: AdapterStatus, send: Dispatch, p: UiPalette) -> View {
        let requires_service = cfg!(windows) && !status.service;
        #[cfg(target_os = "android")]
        let revoked = status.reauthorize.is_some();
        #[cfg(not(target_os = "android"))]
        let revoked = false;
        let (label, tone) = if revoked {
            ("VPN 授权已撤销", Tone::Amber)
        } else if !status.supported && requires_service {
            ("仅服务模式可用", Tone::Amber)
        } else if !status.supported {
            ("当前宿主不可用", Tone::Amber)
        } else if cfg!(target_os = "android") && status.running {
            ("运行中", Tone::Green)
        } else if cfg!(target_os = "android") && status.enabled {
            ("已启用 · 尚未运行", Tone::Neutral)
        } else if status.enabled {
            ("已启用", Tone::Green)
        } else {
            ("未启用", Tone::Neutral)
        };
        let interface =
            status
                .interface
                .as_deref()
                .unwrap_or(if status.enabled && !status.running {
                    "尚未运行"
                } else {
                    "未建立"
                });
        let toggle = send.clone();
        let refresh = send.clone();
        let enabled = status.enabled;
        #[cfg(target_os = "android")]
        let reauthorize = status.reauthorize.map(|label| {
            let send = send.clone();
            row_item(p, true).child(
                action_button_sm(label, ButtonVariant::Primary, p, move || {
                    send(Action::SetVirtualNetworkEnabled(true));
                })
                .disabled(!status.supported || !status.can_manage_local),
            )
        });
        #[cfg(not(target_os = "android"))]
        let reauthorize = None::<View>;
        view().flex_col().child(reauthorize)
            .child(row_item(p, true)
                .child(button_row().child(badge(label, tone, p))
                    .child(status.conflicts.any().then(|| badge("地址冲突", Tone::Amber, p))))
                .child(button_row()
                    .child(action_button_sm(if enabled || revoked { "关闭虚拟组网" } else { "启用虚拟组网" },
                        if enabled || revoked { ButtonVariant::Secondary } else { ButtonVariant::Primary }, p,
                        move || toggle(Action::SetVirtualNetworkEnabled(!(enabled || revoked))))
                        .disabled((status.stale && !revoked) || !status.supported || !status.can_manage_local))
                    .child(action_button_sm("刷新状态", ButtonVariant::Ghost, p,
                        move || refresh(Action::RefreshVirtualNetwork)))))
            .child((!status.supported && requires_service).then(|| inline_note(
                "Windows 单进程模式不能启用虚拟网卡。请切换到后台服务模式；当前界面不会请求 UAC 提权。",
                Tone::Amber, p,
            )))
            .child(status.reason.map(|reason| inline_note(reason, Tone::Amber, p)))
            .child(row_kv("虚拟网卡", format!("{interface} · MTU {}", status.mtu), true, p))
            .child(row_item(p, true)
                .when(cfg!(target_os = "android"), |row| row.flex_col().items_stretch())
                .child(status.ipv4.map_or_else(
                    || text("IPv4  未分配").text_color(p.text_2).into_element(),
                    |address| copy_virtual_address("IPv4", address, p).into_element(),
                ))
                .child(status.ipv6.map_or_else(
                    || text("IPv6  未分配").text_color(p.text_2).into_element(),
                    |address| copy_virtual_address("IPv6", address, p).into_element(),
                )))
            .child(row_kv("IPv4 地址池", status.pool.ipv4_cidr, true, p))
            .child(row_kv("IPv6 ULA /48", status.pool.ipv6_ula_cidr, status.conflicts.any(), p))
            .children([("IPv4", status.conflicts.ipv4), ("IPv6", status.conflicts.ipv6)]
                .into_iter().filter_map(|(family, reason)| {
                    let detail = match reason? {
                        LocalVipConflict::PhysicalOverlap => "与本机物理网段重叠，物理网络优先。移除重叠后可恢复使用。",
                        LocalVipConflict::AllocationCollision if !status.can_claim => "与其他成员的分配地址冲突，请联系本机管理员重新申领。",
                        LocalVipConflict::AllocationCollision if status.service => "与其他成员的分配地址冲突，请通过 miocube set 指定新的地址 salt。",
                        LocalVipConflict::AllocationCollision => "与其他成员的分配地址冲突，已暂停使用。",
                    };
                    Some(inline_note(format!("{family} {detail}"), Tone::Amber, p))
                }))
            .child((status.can_claim && !status.service && status.supported).then(|| {
                action_button_sm("重新申领无冲突地址", ButtonVariant::Secondary, p,
                    move || send(Action::ClaimVirtualIpConflict { ipv4: None, ipv6: None }))
                    .disabled(status.stale).self_start()
            }))
    }

    fn pool_editor(
        current_ipv4: String,
        state: Signal<Snapshot>,
        send: Dispatch,
        p: UiPalette,
    ) -> View {
        let ipv4 = signal(current_ipv4);
        let ipv6 = signal(String::new());
        row_sub_item(p, false)
            .flex_col()
            .items_start()
            .child(
                button_row()
                    .w_full()
                    .items_end()
                    .child(
                        text_field("IPv4 CIDR", "100.64.0.0/10", ipv4, p)
                            .flex_1()
                            .min_w(px(144.0)),
                    )
                    .child(
                        text_field("IPv6 ULA /48（可选）", "留空保留当前前缀", ipv6, p)
                            .flex_1()
                            .min_w(px(144.0)),
                    ),
            )
            .child(inline_note(
                "变更地址池会让现有虚拟 IP 连接短暂中断。",
                Tone::Amber,
                p,
            ))
            .child(
                action_button_sm("应用地址池", ButtonVariant::Primary, p, move || {
                    send(Action::SetVirtualNetworkPool {
                        ipv4_cidr: ipv4.get_untracked().trim().to_owned(),
                        ipv6_ula: optional_field(ipv6),
                    });
                })
                .disabled(move || {
                    state.with(|s| s.virtual_network_stale) || ipv4.with(|s| s.trim().is_empty())
                })
                .self_start(),
            )
    }

    fn optional_field(value: Signal<String>) -> Option<String> {
        let value = value.get_untracked();
        let value = value.trim();
        (!value.is_empty()).then(|| value.to_owned())
    }

    fn subnet_routes_card(state: Signal<Snapshot>, send: Dispatch, p: UiPalette) -> View {
        let providers = computed(move || {
            state.with(|snapshot| {
                let labels = snapshot
                    .devices
                    .iter()
                    .filter_map(|device| {
                        Some((
                            virtual_network_key(&device.id).ok()?,
                            provider_device_label(device),
                        ))
                    })
                    .collect::<std::collections::BTreeMap<_, _>>();
                (local_provider(snapshot), labels)
            })
        });
        let routes = computed(move || {
            state.with(|snapshot| {
                snapshot
                    .virtual_network
                    .as_ref()
                    .map(|status| status.routes.clone())
                    .unwrap_or_default()
            })
        });
        let show_advertise = computed(move || {
            state.with(|snapshot| {
                snapshot.virtual_network.as_ref().is_some_and(|status| {
                    status.can_manage_local
                        && (!cfg!(target_os = "android")
                            || (status.running
                                && status.local_ipv4.is_some()
                                && !status.local_physical_subnets.is_empty()))
                })
            })
        });
        let tun_guidance = computed(move || {
            state.with(|s| {
                let status = s.virtual_network.as_ref()?;
                if !status.supported {
                    Some("当前宿主不支持 L3 子网路由宣告。")
                } else if !status.enabled {
                    Some("请先启用本机虚拟网卡后再宣告局域网网段。")
                } else if !status.running {
                    Some("虚拟网卡尚未运行（或驱动启动失败），暂不可宣告网段。")
                } else if cfg!(target_os = "android") && status.local_ipv4.is_none() {
                    Some("暂停提供：缺少本机 IPv4 虚拟地址。")
                } else if cfg!(target_os = "android") && status.local_physical_subnets.is_empty() {
                    Some("暂停提供：没有可用的直连 Wi-Fi 私网。仍可通过 4via6 访问远端子网。")
                } else {
                    None
                }
            })
        });
        let guarantees_physical_precedence = computed(move || {
            state.with(|snapshot| {
                snapshot
                    .virtual_network
                    .as_ref()
                    .is_some_and(|status| status.guarantees_physical_precedence)
            })
        });
        let cidr = signal(String::new());
        let label = signal(String::new());
        let backup_for = signal(String::new());
        let is_backup = signal(false);
        #[cfg(all(target_os = "android", feature = "host-runtime"))]
        let wifi = computed(move || state.with(|snapshot| snapshot.wifi_selection));
        let can_advertise = computed(move || {
            show_advertise.get()
                && tun_guidance.get().is_none()
                && !state.with(|s| s.virtual_network_stale)
                && cidr.with(|v| {
                    if cfg!(target_os = "android") {
                        state.with(|s| {
                            s.virtual_network.as_ref().is_some_and(|status| {
                                wifi_covers(&status.local_physical_subnets, v.trim())
                            })
                        })
                    } else {
                        !v.trim().is_empty()
                    }
                })
        });
        let advertise = send.clone();
        view()
            .flex_col()
            .gap(px(8.0))
            .child(section_block_header("子网路由（L3 转发与 4via6）", p))
            .child(cfg!(target_os = "android").then(|| {
                inline_note("只宣告你信任的 Wi-Fi。断开或更换网络后，即使网段和地址相同，也需在本机重新确认。", Tone::Neutral, p)
            }))
            .child(when(
                move || !cfg!(target_os = "android") && !guarantees_physical_precedence.get(),
                move || {
                    inline_note(
                        "裸 IPv4 不可用：当前宿主无法保证物理网段优先。",
                        Tone::Amber,
                        p,
                    )
                },
            ))
            .child(
                row_list(p)
                    .child(when(
                        move || routes.with(Vec::is_empty),
                        move || empty_row("暂无子网路由。宣告网段后，由网络管理员批准提供者。", p),
                    ))
                    .child(each(
                        routes,
                        |route| route.route_id.clone(),
                        move |route, index| {
                            let send = send.clone();
                            let context = computed(move || {
                                state.with(|snapshot| {
                                    let status = snapshot.virtual_network.as_ref()?;
                                    Some((
                                        providers.with(|(local, labels)| {
                                            let names = route.with(|r| r.offers.iter().map(|offer| {
                                                labels.get(&offer.provider).cloned().unwrap_or_else(|| short_node_id(&offer.provider.to_string()))
                                            }).collect::<Vec<_>>());
                                            (*local, names)
                                        }),
                                        snapshot.runtime_mode.is_service_attached(),
                                        snapshot.conflict_page.as_ref().filter(|(q, _)| route.with(|r| r.route_id == q.route_id)).cloned(),
                                        #[cfg(target_os = "android")]
                                        snapshot.virtual_network_runtime.as_ref().and_then(|runtime| {
                                            route.with(|r| runtime.routes.get(&r.route_id).cloned())
                                        }),
                                        RouteControls {
                                            #[cfg(all(target_os = "android", feature = "host-runtime"))]
                                            selection: snapshot.wifi_selection,
                                            stale: snapshot.virtual_network_stale,
                                            can_manage_local: status.can_manage_local,
                                            #[cfg(all(target_os = "android", feature = "host-runtime"))]
                                            can_confirm: show_advertise.get()
                                                && route.with(|r| wifi_covers(&status.local_physical_subnets, &r.prefix)),
                                            can_withdraw: !cfg!(target_os = "android") || show_advertise.get(),
                                            can_accept: (cfg!(target_os = "android")
                                                || status.supported)
                                                && status.can_manage_local,
                                            can_approve: status.can_approve_routes,
                                        },
                                    ))
                                })
                            });
                            dynamic(move || {
                                #[cfg(not(target_os = "android"))]
                                let ((local, names), attached, page, controls) = context.get()?;
                                #[cfg(target_os = "android")]
                                let ((local, names), attached, page, installed, controls) = context.get()?;
                                Some(route.with(|route| {
                                    subnet_route_row(
                                        route,
                                        local,
                                        &names,
                                        attached,
                                        page.as_ref(),
                                        #[cfg(target_os = "android")]
                                        installed.as_ref(),
                                        controls,
                                        send.clone(),
                                        p,
                                    )
                                    .border_b(move || {
                                        px(
                                            if index.get() + 1 < routes.with(Vec::len)
                                                || show_advertise.get()
                                            {
                                                1.0
                                            } else {
                                                0.0
                                            },
                                        )
                                    })
                                }))
                            })
                        },
                    ))
                    .child(dynamic(move || {
                        #[cfg(all(target_os = "android", feature = "host-runtime"))]
                        if state.with(|s| s.virtual_network.as_ref().is_some_and(|v| v.running && v.local_ipv4.is_some()))
                            && let Some(reason) = crate::android_bridge::running_client().and_then(|client| client.android_exit_failure())
                        {
                            return Some(inline_note(format!("局域网提供已暂停：{reason}"), Tone::Amber, p));
                        }
                        tun_guidance.get().map(|message| inline_note(message, Tone::Amber, p))
                    }))
                    .child(when(show_advertise, move || {
                        let advertise = advertise.clone();
                        row_sub_item(p, false)
                            .pl(px(16.0))
                            .flex_col()
                            .items_start()
                            .child(
                                text("宣告本机局域网网段")
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::MEDIUM),
                            )
                            .child(dynamic(move || {
                                if !cfg!(target_os = "android") {
                                    return None;
                                }
                                state.with(|s| {
                                    let status = s.virtual_network.as_ref()?;
                                    Some(view().flex_col().gap(px(6.0))
                                        .child(text("选择直连网段，也可填写其中更小的网段。").text_color(p.text_2))
                                        .child(button_row().children(status.local_physical_subnets.iter().map(|prefix| {
                                            let selected = prefix.clone();
                                            action_button_sm(prefix, ButtonVariant::Secondary, p, move || cidr.set(selected.clone()))
                                        }))))
                                })
                            }))
                            .child(dynamic(move || {
                                button_row()
                                    .child(tab_button(
                                        "新站点",
                                        !is_backup.get(),
                                        None,
                                        move || is_backup.set(false),
                                        p,
                                    ))
                                    .child(tab_button(
                                        "作为备提供者",
                                        is_backup.get(),
                                        None,
                                        move || is_backup.set(true),
                                        p,
                                    ))
                            }))
                            .child(
                                button_row()
                                    .w_full()
                                    .items_end()
                                    .when(cfg!(target_os = "android"), |row| row.flex_col().items_stretch())
                                    .child(
                                        text_field("CIDR", "192.168.10.0/24", cidr, p)
                                            .flex_1()
                                            .min_w(px(144.0)),
                                    )
                                    .child(dynamic(move || {
                                        if is_backup.get() {
                                            text_field(
                                                "目标路由 ID",
                                                "已有站点的 route_id",
                                                backup_for,
                                                p,
                                            )
                                        } else {
                                            text_field(
                                                "备注标签（可选）",
                                                "新站点名称，例如：办公室",
                                                label,
                                                p,
                                            )
                                        }
                                        .flex_1()
                                        .min_w(px(144.0))
                                    }))
                                    .child(dynamic(move || {
                                        let advertise = advertise.clone();
                                        #[cfg(all(target_os = "android", feature = "host-runtime"))]
                                        let selection = wifi.get();
                                        action_button_sm(
                                            if cfg!(target_os = "android") { "确认并宣告当前 Wi-Fi 网段" } else { "宣告网段" },
                                            ButtonVariant::Primary,
                                            p,
                                            move || {
                                                advertise(Action::AdvertiseSubnetRoute {
                                                    #[cfg(all(target_os = "android", feature = "host-runtime"))]
                                                    selection,
                                                    cidr: cidr.get_untracked().trim().to_owned(),
                                                    route_id: None,
                                                    label: if is_backup.get_untracked() {
                                                        None
                                                    } else {
                                                        optional_field(label)
                                                    },
                                                    backup_for: if is_backup.get_untracked() {
                                                        optional_field(backup_for)
                                                    } else {
                                                        None
                                                    },
                                                    auto_approve: false,
                                                    initial_rules: Vec::new(),
                                                });
                                            },
                                        )
                                        .disabled(
                                            move || {
                                                !can_advertise.get()
                                                    || (is_backup.get()
                                                        && backup_for.with(|v| v.trim().is_empty()))
                                            },
                                        )
                                    })),
                            )
                            .child(dynamic(move || {
                                cidr.with(|value| {
                                    let value = value.trim();
                                    let message = if value.is_empty() {
                                        return None;
                                    } else if !valid_advertised_ipv4_prefix(value) {
                                        "请输入 IPv4 网段，例如 192.168.10.0/24。"
                                    } else if cfg!(target_os = "android") && !state.with(|s| {
                                        s.virtual_network.as_ref().is_some_and(|v| wifi_covers(&v.local_physical_subnets, value))
                                    }) {
                                        "请选择当前 Wi-Fi 直连网段或其中的子网，地址须从网段起点开始。"
                                    } else {
                                        return None;
                                    };
                                    Some(text(message).text_size(px(12.0)).text_color(p.red))
                                })
                            }))
                    })),
            )
    }

    fn local_provider(snapshot: &Snapshot) -> Option<VerifyingKeyId> {
        snapshot
            .devices
            .iter()
            .find(|d| d.own)
            .and_then(|d| virtual_network_key(&d.id).ok())
    }

    #[cfg(not(target_os = "android"))]
    fn route_status(route: &SubnetRouteViewDto) -> (&'static str, Tone) {
        use SubnetRouteBlockReason::*;
        if route.installed {
            ("生效中", Tone::Green)
        } else if !route.offers.is_empty()
            && route
                .offers
                .iter()
                .all(|offer| offer.approval == SubnetOfferApproval::Withdrawn)
        {
            ("已撤回", Tone::Neutral)
        } else {
            match route.blocked_reason {
                Some(LocalOverlap) => ("本地网段重叠阻塞", Tone::Amber),
                Some(RemoteOverlap) => ("远端网段重叠阻塞", Tone::Amber),
                Some(PoolOverlap) => ("与虚拟 IPv4 地址池重叠", Tone::Amber),
                Some(SiteIdCollision) => ("站点 ID 冲突", Tone::Amber),
                Some(Via6PrefixUnavailable) => ("缺少可用的 4via6 站点前缀", Tone::Amber),
                Some(PhysicalPrecedenceUnavailable) => ("无法保证物理网段优先", Tone::Amber),
                Some(UnsupportedPlatform) => ("当前宿主不可用", Tone::Amber),
                Some(ApprovalConflict) => ("批准冲突", Tone::Amber),
                Some(NotApproved) => ("待管理员审批", Tone::Blue),
                Some(Disabled) if route.local_accepted => ("已接受 · 路由尚未启用", Tone::Amber),
                _ if !route
                    .offers
                    .iter()
                    .any(|offer| offer.approval == SubnetOfferApproval::Approved) =>
                {
                    ("待管理员审批", Tone::Blue)
                }
                _ if route.local_accepted => ("已接受 · 未生效", Tone::Neutral),
                _ => ("已批准 · 未接受", Tone::Blue),
            }
        }
    }

    fn wifi_covers(candidates: &[String], value: &str) -> bool {
        fn parse(cidr: &str) -> Option<(u32, u8)> {
            let (ip, bits) = cidr.split_once('/')?;
            let ip = u32::from(ip.parse::<std::net::Ipv4Addr>().ok()?);
            let bits = bits.parse::<u8>().ok()?;
            (1..=32).contains(&bits).then_some((ip, bits))
        }
        let Some((ip, bits)) = parse(value) else {
            return false;
        };
        candidates
            .iter()
            .filter_map(|s| parse(s))
            .any(|(base, len)| {
                len <= bits
                    && ip & (u32::MAX << (32 - len)) == base
                    && ip & (u32::MAX << (32 - bits)) == ip
            })
    }

    fn valid_advertised_ipv4_prefix(value: &str) -> bool {
        value.split_once('/').is_some_and(|(address, len)| {
            address.parse::<std::net::Ipv4Addr>().is_ok()
                && len.parse::<u8>().is_ok_and(|len| len <= 32)
        })
    }

    fn accept_route_button(
        route: &SubnetRouteViewDto,
        mode: SubnetAcceptMode,
        controls: RouteControls,
        send: Dispatch,
        p: UiPalette,
    ) -> impl IntoElement {
        let id = route.route_id.clone();
        action_button_xs(
            match mode {
                SubnetAcceptMode::BareIpv4 => "裸 IPv4 接受",
                SubnetAcceptMode::Via6 => "以 4via6 接受",
            },
            if mode == SubnetAcceptMode::Via6 {
                ButtonVariant::Primary
            } else {
                ButtonVariant::Secondary
            },
            p,
            move || {
                send(Action::AcceptSubnetRoute {
                    route_id: id.clone(),
                    mode,
                    preferred_provider: None,
                })
            },
        )
        .disabled(!route_accept_enabled(
            route,
            mode,
            controls.can_accept && !controls.stale,
        ))
    }

    pub(crate) fn route_accept_enabled(
        route: &SubnetRouteViewDto,
        mode: SubnetAcceptMode,
        member_can_accept: bool,
    ) -> bool {
        member_can_accept && can_select_route_mode(route, mode)
    }

    fn can_select_route_mode(route: &SubnetRouteViewDto, mode: SubnetAcceptMode) -> bool {
        route.preflight(mode).is_available()
            && !(route.local_accepted && route.accept_mode == Some(mode))
    }

    fn route_preflight_notes(route: &SubnetRouteViewDto) -> Vec<String> {
        use SubnetRouteBlockReason::*;
        let mut notes = Vec::new();
        for mode in [SubnetAcceptMode::BareIpv4, SubnetAcceptMode::Via6] {
            for blocker in route.preflight(mode).blockers() {
                let conflicts = blocker.detail.as_ref().map_or_else(
                    || blocker.conflicts.join("、"),
                    |summary| format!("共 {} 项", summary.count),
                );
                let note = match blocker.reason {
                    LocalOverlap if mode == SubnetAcceptMode::Via6 => format!(
                        "4via6 站点前缀 {} 与本机物理 IPv6 网段重叠：{}。",
                        route.via6_prefix, conflicts
                    ),
                    LocalOverlap => format!("裸 IPv4 与本机物理 IPv4 网段重叠：{conflicts}。"),
                    PoolOverlap => format!("裸 IPv4 与虚拟地址池重叠：{conflicts}。"),
                    RemoteOverlap => format!(
                        "已接受的裸 IPv4 路由与本站点重叠：{conflicts}。要切换到本站点，请先取消接受这些路由。"
                    ),
                    PhysicalPrecedenceUnavailable => {
                        "裸 IPv4 不可用：当前宿主无法保证物理网段优先。".into()
                    }
                    SiteIdCollision => format!(
                        "站点 ID {} 与路由 {conflicts} 冲突，两种模式均不可用。",
                        route.site_id
                    ),
                    Via6PrefixUnavailable => "4via6 不可用：缺少有效的 ULA 或站点 ID。".into(),
                    UnsupportedPlatform => "当前宿主不支持子网路由。".into(),
                    ApprovalConflict => "批准冲突，请管理员撤销不再保留的批准。".into(),
                    NotApproved => "待管理员审批。".into(),
                    Disabled => "子网路由尚未启用。".into(),
                };
                if !notes.contains(&note) {
                    notes.push(note);
                }
            }
        }
        if !route.bare_ipv4_preflight.is_available()
            && can_select_route_mode(route, SubnetAcceptMode::Via6)
        {
            notes.push("可使用 4via6 接受本站点。".into());
        }
        notes
    }

    #[derive(Clone, Copy, PartialEq)]
    struct RouteControls {
        #[cfg(all(target_os = "android", feature = "host-runtime"))]
        selection: Option<miocube_native::native_client::WifiSelection>,
        #[cfg(all(target_os = "android", feature = "host-runtime"))]
        can_confirm: bool,
        can_withdraw: bool,
        stale: bool,
        can_manage_local: bool,
        can_accept: bool,
        can_approve: bool,
    }

    fn subnet_route_row(
        route: &SubnetRouteViewDto,
        local: Option<VerifyingKeyId>,
        names: &[String],
        attached: bool,
        page: Option<&crate::node::ConflictDetail>,
        #[cfg(target_os = "android")] installed: Option<&SubnetRouteInstallability>,
        controls: RouteControls,
        send: Dispatch,
        p: UiPalette,
    ) -> View {
        #[cfg(not(target_os = "android"))]
        let (label, tone, installed) = {
            let (label, tone) = route_status(route);
            (label, tone, route.installed)
        };
        #[cfg(target_os = "android")]
        let (label, tone, installed) = {
            let (label, tone) =
                installed.map_or(("安装状态待确认", Tone::Neutral), android_install_label);
            (
                label,
                tone,
                installed == Some(&SubnetRouteInstallability::Installed),
            )
        };
        // The host marks both modes when there is no consumer route. An
        // offline remote still qualifies; physical blockers are mode-specific.
        let has_remote_provider = ![&route.bare_ipv4_preflight, &route.via6_preflight]
            .iter()
            .all(|preflight| {
                preflight.blockers().iter().any(|blocker| {
                    use SubnetRouteBlockReason::*;
                    matches!(blocker.reason, NotApproved | ApprovalConflict | Disabled)
                })
            });
        let id = route.route_id.clone();
        row_item(p, true)
            .flex_col()
            .items_start()
            .gap(px(5.0))
            .child(
                button_row()
                    .child(
                        text(route.prefix.clone())
                            .font_family("Consolas, monospace")
                            .font_weight(FontWeight::SEMIBOLD),
                    )
                    .child(
                        route
                            .label
                            .as_ref()
                            .map(|label| text(label.clone()).text_color(p.text_2)),
                    )
                    .child(
                        (!cfg!(target_os = "android")
                            || has_remote_provider
                            || route.accept_mode.is_some()
                            || route.blocked_reason
                                == Some(SubnetRouteBlockReason::ApprovalConflict))
                        .then(|| badge(label, tone, p)),
                    ),
            )
            .child(
                text(format!("路由 ID：{}", route.route_id))
                    .text_size(px(11.0))
                    .text_color(p.text_3),
            )
            .child(
                (route.accept_mode.is_some() || has_remote_provider).then(|| {
                    button_row()
                        .child(route.accept_mode.map(|mode| {
                            kv_row(
                                if installed {
                                    "生效方式"
                                } else if !route.local_accepted {
                                    "原选择 · 当前不适用"
                                } else {
                                    "接受方式"
                                },
                                match mode {
                                    SubnetAcceptMode::BareIpv4 => "裸 IPv4",
                                    SubnetAcceptMode::Via6 => "4via6",
                                },
                                p,
                            )
                            .py(px(0.0))
                        }))
                        .child(
                            (!route.via6_prefix.is_empty()
                                && (has_remote_provider
                                    || route.accept_mode == Some(SubnetAcceptMode::Via6)))
                            .then(|| kv_row("4via6 /96", &route.via6_prefix, p).py(px(0.0))),
                        )
                }),
            )
            .child(
                (!has_remote_provider && route.accept_mode.is_some()).then(|| {
                    inline_note("本机已保存选择，当前没有获批的远端提供者。", Tone::Amber, p)
                }),
            )
            .child(
                (!route.offers.is_empty())
                    .then(|| text("提供者").text_size(px(12.0)).text_color(p.text_3)),
            )
            .children(route.offers.iter().zip(names).map(|(offer, name)| {
                subnet_offer_row(
                    offer,
                    local,
                    name,
                    controls,
                    route.active_provider == Some(offer.provider),
                    send.clone(),
                    p,
                )
            }))
            .children(
                route_preflight_notes(route)
                    .into_iter()
                    .filter(|_| {
                        has_remote_provider
                            || route.blocked_reason
                                == Some(SubnetRouteBlockReason::ApprovalConflict)
                    })
                    .map(|note| inline_note(note, Tone::Amber, p)),
            )
            .child(
                (attached && has_remote_provider && !controls.stale)
                    .then(|| conflict_details(route, page, send.clone(), p)),
            )
            .child(
                button_row()
                    .child(
                        (!cfg!(target_os = "android") && has_remote_provider).then(|| {
                            accept_route_button(
                                route,
                                SubnetAcceptMode::BareIpv4,
                                controls,
                                send.clone(),
                                p,
                            )
                        }),
                    )
                    .child(has_remote_provider.then(|| {
                        accept_route_button(
                            route,
                            SubnetAcceptMode::Via6,
                            controls,
                            send.clone(),
                            p,
                        )
                    }))
                    .child(route.accept_mode.is_some().then(|| {
                        action_button_xs("取消接受", ButtonVariant::Ghost, p, move || {
                            send(Action::UnacceptSubnetRoute {
                                route_id: id.clone(),
                            })
                        })
                        .disabled(controls.stale || !controls.can_manage_local)
                    })),
            )
    }

    fn conflict_details(
        route: &SubnetRouteViewDto,
        page: Option<&crate::node::ConflictDetail>,
        send: Dispatch,
        p: UiPalette,
    ) -> View {
        use miocube_types::virtual_network::SubnetConflictQuery;
        let mut body = view().flex_col().min_w(px(0.0));
        for mode in [SubnetAcceptMode::BareIpv4, SubnetAcceptMode::Via6] {
            for blocker in route.preflight(mode).blockers() {
                let Some(summary) = &blocker.detail else {
                    continue;
                };
                let mut query = SubnetConflictQuery {
                    revision: summary.revision,
                    route_id: route.route_id.clone(),
                    mode,
                    reason: blocker.reason,
                    offset: 0,
                };
                let mut action = "查看冲突";
                if let Some((current, result)) = page
                    && current.revision == query.revision
                    && current.mode == mode
                    && current.reason == query.reason
                {
                    body = body.child(text(result.conflicts.join("、")).text_size(px(12.0)));
                    if let Some(offset) = result.next_offset {
                        query.offset = offset;
                        action = "下一页";
                    } else if current.offset > 0 {
                        action = "返回首页";
                    } else {
                        continue;
                    }
                }
                let label = match mode {
                    SubnetAcceptMode::BareIpv4 => "裸 IPv4",
                    SubnetAcceptMode::Via6 => "4via6",
                };
                let dispatch = send.clone();
                let title = format!("{label} · {action}（{} 项）", summary.count);
                body = body.child(action_button_xs(
                    &title,
                    ButtonVariant::Ghost,
                    p,
                    move || dispatch(Action::SubnetConflicts(query.clone())),
                ));
            }
        }
        body
    }

    fn provider_device_label(device: &Device) -> String {
        if device.own {
            "本机".to_owned()
        } else {
            format!("{} · {}", device_name(device), short_node_id(&device.id))
        }
    }

    fn provider_label(devices: &[Device], id: VerifyingKeyId) -> String {
        devices
            .iter()
            .find(|device| virtual_network_key(&device.id).ok() == Some(id))
            .map_or_else(|| short_node_id(&id.to_string()), provider_device_label)
    }

    fn subnet_offer_row(
        offer: &SubnetOfferDto,
        local: Option<VerifyingKeyId>,
        name: &str,
        controls: RouteControls,
        active: bool,
        send: Dispatch,
        p: UiPalette,
    ) -> View {
        use SubnetOfferApproval::*;
        let (approval, tone) = match offer.approval {
            Approved => ("已批准", Tone::Green),
            Conflicted => ("批准冲突", Tone::Amber),
            Pending => ("待审批", Tone::Blue),
            Revoked => ("已撤销批准", Tone::Neutral),
            Withdrawn => ("已撤回", Tone::Neutral),
        };
        let offer_id = offer.offer_id;
        let withdraw = send.clone();
        let target = offer.backup_for_route_id.clone();
        button_row()
            .child(text(name.to_owned()).text_color(p.text_1))
            .child(badge(approval, tone, p))
            .child(
                matches!(offer.approval, Pending | Revoked | Conflicted).then(|| {
                    let intent = if let Some(id) = &target {
                        format!("申请作为备提供者 → 目标路由 {id}")
                    } else {
                        let mut site = String::from("独立新站点");
                        if let Some(label) = &offer.label {
                            site.push_str(&format!(" · {label}"));
                        }
                        if let Some(id) = &offer.route_id {
                            site.push_str(&format!(" · 路由 ID：{id}"));
                        }
                        site
                    };
                    text(format!("{intent} · {}", offer.prefix))
                        .text_size(px(12.5))
                        .text_color(p.text_2)
                }),
            )
            .child(
                if cfg!(target_os = "android")
                    && Some(offer.provider) == local
                    && offer.approval == Approved
                {
                    Some(if offer.provider_online {
                        badge("本机提供中", Tone::Green, p)
                    } else {
                        badge("本机已暂停", Tone::Amber, p)
                    })
                } else if active && offer.approval == Approved {
                    Some(badge("当前提供者", Tone::Green, p))
                } else if Some(offer.provider) != local && offer.approval != Withdrawn {
                    Some(if offer.provider_online {
                        badge("在线", Tone::Green, p)
                    } else {
                        badge("未连接", Tone::Neutral, p)
                    })
                } else {
                    None
                },
            )
            .child({
                #[cfg(all(target_os = "android", feature = "host-runtime"))]
                {
                    (controls.can_confirm
                        && controls.selection.is_some()
                        && Some(offer.provider) == local
                        && offer.approval == Approved
                        && !offer.provider_online)
                        .then(|| {
                            let confirm = send.clone();
                            action_button_xs(
                                "重新确认当前 Wi-Fi",
                                ButtonVariant::Primary,
                                p,
                                move || {
                                    confirm(Action::ReconfirmSubnetRoute {
                                        selection: controls.selection,
                                        offer_id,
                                    })
                                },
                            )
                            .disabled(controls.stale)
                        })
                }
                #[cfg(not(all(target_os = "android", feature = "host-runtime")))]
                None::<View>
            })
            .child(
                (controls.can_manage_local
                    && Some(offer.provider) == local
                    && offer.approval != Withdrawn)
                    .then(|| {
                        action_button_xs("撤回宣告", ButtonVariant::Ghost, p, move || {
                            withdraw(Action::WithdrawSubnetRoute { offer_id })
                        })
                        .disabled(controls.stale || !controls.can_withdraw)
                    }),
            )
            .child(offer.approval_action(controls.can_approve).map(|action| {
                let revoke = action == SubnetApprovalAction::Revoke;
                action_button_xs(
                    if revoke {
                        "撤销批准"
                    } else if target.is_some() {
                        "确认关联为备提供者"
                    } else {
                        "批准提供者"
                    },
                    ButtonVariant::Secondary,
                    p,
                    move || {
                        send(if revoke {
                            Action::RevokeSubnetRoute { offer_id }
                        } else {
                            Action::ApproveSubnetRoute {
                                offer_id,
                                provider: None,
                                route_id: target.clone(),
                                priority: None,
                                initial_rules: Vec::new(),
                            }
                        })
                    },
                )
                .disabled(controls.stale)
            }))
    }

    fn virtual_acl_card(state: Signal<Snapshot>, send: Dispatch, p: UiPalette) -> View {
        let pick_provider = signal(false);
        let acl = computed(move || state.with(|s| s.acl_view().rules().cloned()));
        let loaded_provider = computed(move || acl.with(|a| a.as_ref().map(|a| a.provider)));
        let provider = computed(move || state.with(|s| s.acl_view().selected()));
        let providers = computed(move || {
            state.with(|s| {
                s.acl_view()
                    .providers()
                    .map(|(id, device)| (id, provider_device_label(device)))
                    .collect::<Vec<_>>()
            })
        });
        let read_only = computed(move || {
            state.with(|s| {
                let view = s.acl_view();
                view.can_save(view.selected()).err()
            })
        });
        let editable = computed(move || read_only.get().is_none());
        let refresh = send.clone();
        let choose = send.clone();
        let edit = send.clone();
        view()
            .flex_col()
            .gap(px(8.0))
            .child(section_block_header("虚拟组网访问控制", p))
            .child(
                button_row()
                    .child(badge("默认拒绝（Default Deny）", Tone::Amber, p))
                    .child(text("虚拟 IP（L1）与子网（L3）分别授权。").text_color(p.text_2)),
            )
            .child(
                button_row()
                    .child(text(move || {
                        provider.get().map_or_else(
                            || "提供者：尚未读取".to_owned(),
                            |id| {
                                format!(
                                    "提供者：{}",
                                    state.with(|s| provider_label(&s.devices, id))
                                )
                            },
                        )
                    }))
                    .child(action_button_sm(
                        "刷新规则",
                        ButtonVariant::Secondary,
                        p,
                        move || {
                            refresh(Action::RefreshVirtualNetworkAcl {
                                provider: provider.get_untracked(),
                            });
                        },
                    ))
                    .child(action_button_sm(
                        "选择提供者",
                        ButtonVariant::Ghost,
                        p,
                        move || pick_provider.update(|open| *open = !*open),
                    )),
            )
            .child(when(pick_provider, move || {
                let choose = choose.clone();
                button_row()
                    .child(section_header("读取指定设备的访问规则", None, p))
                    .child(each(
                        providers,
                        |(id, _)| *id,
                        move |entry, _| {
                            let choose = choose.clone();
                            dynamic(move || {
                                let (id, label) = entry.get();
                                let choose = choose.clone();
                                action_button_sm(
                                    label,
                                    if provider.get() == Some(id) {
                                        ButtonVariant::Soft
                                    } else {
                                        ButtonVariant::Ghost
                                    },
                                    p,
                                    move || {
                                        pick_provider.set(false);
                                        choose(Action::RefreshVirtualNetworkAcl {
                                            provider: Some(id),
                                        });
                                    },
                                )
                                .self_start()
                            })
                        },
                    ))
            }))
            .child(dynamic(move || {
                read_only
                    .get()
                    .map(|reason| inline_note(reason, Tone::Neutral, p))
            }))
            .child(dynamic(move || {
                let id = loaded_provider.get()?;
                let edit = edit.clone();
                Some(
                    row_list(p)
                        .child(acl_rule_section(
                            state,
                            acl,
                            editable,
                            id,
                            false,
                            edit.clone(),
                            p,
                        ))
                        .child(acl_rule_section(state, acl, editable, id, true, edit, p)),
                )
            }))
    }

    #[derive(Clone, Copy)]
    struct RuleFields {
        effect: Signal<VirtualNetworkRuleEffect>,
        peer: Signal<String>,
        proto: Signal<Option<VirtualNetworkProto>>,
        ports: Signal<String>,
    }

    impl RuleFields {
        fn new() -> Self {
            Self {
                effect: signal(VirtualNetworkRuleEffect::Deny),
                peer: signal(String::new()),
                proto: signal(None),
                ports: signal(String::new()),
            }
        }

        fn selector(self) -> Result<VirtualNetworkSelectorDto, &'static str> {
            let proto = self.proto.get_untracked();
            let ports = self.ports.get_untracked();
            parse_acl_selector(proto, ports.trim())
        }
    }

    fn parse_acl_selector(
        proto: Option<VirtualNetworkProto>,
        ports: &str,
    ) -> Result<VirtualNetworkSelectorDto, &'static str> {
        let (port_start, port_end) = if ports.is_empty() {
            (None, None)
        } else {
            const INVALID_PORTS: &str = "请输入有效端口或范围（1–65535，如 443 或 8000-8100）。";
            if !matches!(
                proto,
                Some(VirtualNetworkProto::Tcp | VirtualNetworkProto::Udp)
            ) {
                return Err("只有 TCP 或 UDP 规则可指定端口。");
            }
            let (start, end) = ports.split_once('-').unwrap_or((ports, ports));
            let start = start.trim().parse::<u16>().map_err(|_| INVALID_PORTS)?;
            let end = end.trim().parse::<u16>().map_err(|_| INVALID_PORTS)?;
            if start == 0 || start > end {
                return Err(INVALID_PORTS);
            }
            (Some(start), Some(end))
        };
        Ok(VirtualNetworkSelectorDto {
            proto,
            port_start,
            port_end,
        })
    }

    fn rule_peers(
        snapshot: &Snapshot,
        provider: VerifyingKeyId,
        peer: &str,
    ) -> Result<Vec<VerifyingKeyId>, &'static str> {
        if peer.eq_ignore_ascii_case("all") {
            // The ACL wire format addresses concrete members, not a wildcard.
            let peers: Vec<_> = snapshot
                .devices
                .iter()
                .filter_map(|device| virtual_network_key(&device.id).ok())
                .filter(|&id| id != provider)
                .collect();
            return if peers.is_empty() {
                Err("当前没有其他成员可以应用规则。")
            } else {
                Ok(peers)
            };
        }
        let id = virtual_network_key(peer).map_err(|_| "请输入成员的完整节点 ID，或输入 all。")?;
        if id == provider
            || !snapshot
                .devices
                .iter()
                .any(|device| virtual_network_key(&device.id).ok() == Some(id))
        {
            return Err("请选择提供者以外的网络成员。");
        }
        Ok(vec![id])
    }

    fn effect_label(effect: VirtualNetworkRuleEffect) -> &'static str {
        match effect {
            VirtualNetworkRuleEffect::Allow => "允许",
            VirtualNetworkRuleEffect::Deny => "拒绝",
        }
    }

    fn protocol_label(protocol: Option<VirtualNetworkProto>) -> &'static str {
        match protocol {
            None => "any",
            Some(VirtualNetworkProto::Tcp) => "tcp",
            Some(VirtualNetworkProto::Udp) => "udp",
            Some(VirtualNetworkProto::Icmp) => "icmp",
        }
    }

    fn rule_summary(selector: &VirtualNetworkSelectorDto) -> String {
        let proto = protocol_label(selector.proto);
        match selector.port_start.zip(selector.port_end) {
            Some((start, end)) if start != end => format!("{proto} · {start}–{end}"),
            Some((port, _)) => format!("{proto} · {port}"),
            None => proto.to_owned(),
        }
    }

    fn acl_rule_section(
        state: Signal<Snapshot>,
        acl: Memo<Option<VirtualNetworkAclSnapshotDto>>,
        editable: Memo<bool>,
        id: VerifyingKeyId,
        subnet: bool,
        send: Dispatch,
        p: UiPalette,
    ) -> View {
        let adding = signal(false);
        let devices = computed(move || state.with(|snapshot| snapshot.devices.clone()));
        let rows = send.clone();
        view()
            .flex_col()
            .child(
                row_item(p, true)
                    .bg(p.bg_canvas)
                    .child(section_block_header(
                        if subnet {
                            "L3 子网规则"
                        } else {
                            "L1 虚拟 IP 规则"
                        },
                        p,
                    ))
                    .child(when(editable, move || {
                        dynamic(move || {
                            action_button_sm(
                                if adding.get() {
                                    "收起"
                                } else {
                                    "添加规则"
                                },
                                ButtonVariant::Secondary,
                                p,
                                move || adding.update(|open| *open = !*open),
                            )
                        })
                    })),
            )
            .child(dynamic(move || {
                let shown = acl.get().filter(|acl| acl.provider == id)?;
                let devices = devices.get();
                let editable = editable.get();
                let empty = if subnet {
                    shown.subnet_rules.is_empty()
                } else {
                    shown.virtual_ip_rules.is_empty()
                };
                if empty {
                    return Some(empty_row("暂无规则。未授权的访问默认拒绝。", p).into_element());
                }
                let mut list = view().flex_col();
                if subnet {
                    for rule in shown.subnet_rules {
                        let rows = rows.clone();
                        let target = format!(
                            "{} · {}",
                            rule.route_id,
                            rule.sub_prefix.as_deref().unwrap_or("整个网段")
                        );
                        list = list.child(acl_rule_row(
                            &devices,
                            rule.peer,
                            rule.effect,
                            &rule.selector,
                            Some(target),
                            editable.then(|| {
                                let rule = rule.clone();
                                move || {
                                    rows(Action::SetSubnetRule {
                                        provider: Some(id),
                                        route_id: rule.route_id.clone(),
                                        peers: vec![rule.peer],
                                        sub_prefix: rule.sub_prefix.clone(),
                                        selector: rule.selector.clone(),
                                        effect: None,
                                    })
                                }
                            }),
                            p,
                        ));
                    }
                } else {
                    for rule in shown.virtual_ip_rules {
                        let rows = rows.clone();
                        list = list.child(acl_rule_row(
                            &devices,
                            rule.peer,
                            rule.effect,
                            &rule.selector,
                            None,
                            editable.then(|| {
                                let rule = rule.clone();
                                move || {
                                    rows(Action::SetVirtualIpRule {
                                        provider: Some(id),
                                        peers: vec![rule.peer],
                                        selector: rule.selector.clone(),
                                        effect: None,
                                    })
                                }
                            }),
                            p,
                        ));
                    }
                }
                Some(list.into_element())
            }))
            .child(when(
                move || editable.get() && adding.get(),
                move || acl_rule_form(state, id, subnet, send.clone(), p),
            ))
    }

    fn acl_rule_row(
        devices: &[Device],
        peer: VerifyingKeyId,
        effect: VirtualNetworkRuleEffect,
        selector: &VirtualNetworkSelectorDto,
        target: Option<String>,
        remove: Option<impl Fn() + 'static>,
        p: UiPalette,
    ) -> View {
        row_item(p, true)
            .child(
                button_row()
                    .child(badge(
                        effect_label(effect),
                        if effect == VirtualNetworkRuleEffect::Allow {
                            Tone::Green
                        } else {
                            Tone::Red
                        },
                        p,
                    ))
                    .child(text(provider_label(devices, peer)))
                    .child(
                        target.map(|target| text(target).text_size(px(12.0)).text_color(p.text_2)),
                    )
                    .child(
                        text(rule_summary(selector))
                            .font_family("Consolas, monospace")
                            .text_color(p.text_2),
                    ),
            )
            .child(
                remove.map(|remove| action_button_xs("删除规则", ButtonVariant::Danger, p, remove)),
            )
    }

    fn acl_rule_form(
        state: Signal<Snapshot>,
        id: VerifyingKeyId,
        subnet: bool,
        send: Dispatch,
        p: UiPalette,
    ) -> View {
        let fields = RuleFields::new();
        let route = signal(String::new());
        let cidr = signal(String::new());
        let error = signal(None::<&'static str>);
        let mut effects = button_row().child(text("规则动作").text_color(p.text_2));
        for effect in [
            VirtualNetworkRuleEffect::Allow,
            VirtualNetworkRuleEffect::Deny,
        ] {
            effects = effects.child(dynamic(move || {
                action_button_xs(
                    effect_label(effect),
                    if fields.effect.get() == effect {
                        ButtonVariant::Soft
                    } else {
                        ButtonVariant::Ghost
                    },
                    p,
                    move || fields.effect.set(effect),
                )
            }));
        }
        let mut protocols = button_row().child(text("协议").text_color(p.text_2));
        for proto in [
            None,
            Some(VirtualNetworkProto::Tcp),
            Some(VirtualNetworkProto::Udp),
            Some(VirtualNetworkProto::Icmp),
        ] {
            protocols = protocols.child(dynamic(move || {
                action_button_xs(
                    protocol_label(proto),
                    if fields.proto.get() == proto {
                        ButtonVariant::Soft
                    } else {
                        ButtonVariant::Ghost
                    },
                    p,
                    move || {
                        fields.proto.set(proto);
                        if !matches!(
                            proto,
                            Some(VirtualNetworkProto::Tcp | VirtualNetworkProto::Udp)
                        ) {
                            fields.ports.set(String::new());
                        }
                    },
                )
            }));
        }
        row_sub_item(p, false)
            .pl(px(16.0))
            .flex_col()
            .items_start()
            .child(button_row().child(effects).child(protocols))
            .child(
                button_row()
                    .w_full()
                    .items_end()
                    .child(
                        text_field("成员节点 ID 或 all", "all：仅当前其他成员", fields.peer, p)
                            .flex_1()
                            .min_w(px(156.0)),
                    )
                    .child(subnet.then(|| {
                        text_field("路由 ID", "route_id", route, p)
                            .flex_1()
                            .min_w(px(130.0))
                    }))
                    .child(subnet.then(|| {
                        text_field("目标 CIDR（可选）", "留空：整个宣告网段", cidr, p)
                            .flex_1()
                            .min_w(px(144.0))
                    }))
                    .child(when(
                        move || {
                            matches!(
                                fields.proto.get(),
                                Some(VirtualNetworkProto::Tcp | VirtualNetworkProto::Udp)
                            )
                        },
                        move || {
                            text_field("端口或范围（可选）", "443 或 8000-8100", fields.ports, p)
                                .flex_1()
                                .min_w(px(144.0))
                        },
                    )),
            )
            .child(dynamic(move || {
                error.get().map(|error| inline_note(error, Tone::Red, p))
            }))
            .child(
                action_button_sm("保存规则", ButtonVariant::Primary, p, move || {
                    error.set(None);
                    let peers = state.with_untracked(|snapshot| {
                        rule_peers(snapshot, id, fields.peer.get_untracked().trim())
                    });
                    let (selector, peers) = match fields
                        .selector()
                        .and_then(|selector| peers.map(|peers| (selector, peers)))
                    {
                        Ok(rule) => rule,
                        Err(message) => {
                            error.set(Some(message));
                            return;
                        }
                    };
                    let effect = Some(fields.effect.get_untracked());
                    if subnet {
                        let Some(route_id) = optional_field(route) else {
                            error.set(Some("请输入已批准的路由 ID。"));
                            return;
                        };
                        send(Action::SetSubnetRule {
                            provider: Some(id),
                            route_id,
                            peers,
                            sub_prefix: optional_field(cidr),
                            selector,
                            effect,
                        });
                    } else {
                        send(Action::SetVirtualIpRule {
                            provider: Some(id),
                            peers,
                            selector,
                            effect,
                        });
                    }
                })
                .self_start(),
            )
    }

    #[cfg(test)]
    mod virtual_network_tests {
        use super::*;

        use miocube_types::virtual_network::SubnetRoutePreflightDto;

        fn office_route() -> SubnetRouteViewDto {
            SubnetRouteViewDto {
                route_id: "office".into(),
                site_id: 7,
                prefix: "192.168.10.0/24".into(),
                via6_prefix: "fd12:3456:789a:4601:0:7::/96".into(),
                label: None,
                primary_provider: None,
                active_provider: None,
                preferred_provider: None,
                offers: Vec::new(),
                local_accepted: false,
                accept_mode: None,
                installed: false,
                blocked_reason: None,
                overlapping_local_subnets: Vec::new(),
                bare_ipv4_preflight: SubnetRoutePreflightDto::Available,
                via6_preflight: SubnetRoutePreflightDto::Available,
            }
        }

        #[test]
        fn wifi_selection_requires_a_canonical_connected_subnet() {
            let wifi = ["192.168.4.0/24".to_string()];
            assert!(wifi_covers(&wifi, "192.168.4.0/24"));
            assert!(wifi_covers(&wifi, "192.168.4.128/25"));
            assert!(!wifi_covers(&wifi, "192.168.4.0/23"));
            assert!(!wifi_covers(&wifi, "192.168.4.1/24"));
            assert!(!wifi_covers(&wifi, "192.168.5.0/24"));
            assert!(!wifi_covers(&[], "192.168.4.0/24"));
        }

        #[test]
        fn each_button_and_recommendation_uses_its_target_mode() {
            let mut route = office_route();
            for reason in [
                SubnetRouteBlockReason::LocalOverlap,
                SubnetRouteBlockReason::PoolOverlap,
                SubnetRouteBlockReason::PhysicalPrecedenceUnavailable,
                SubnetRouteBlockReason::RemoteOverlap,
            ] {
                route.bare_ipv4_preflight = SubnetRoutePreflightDto::Available;
                route.bare_ipv4_preflight.block(reason, vec![]);
                assert!(!can_select_route_mode(&route, SubnetAcceptMode::BareIpv4));
                assert!(can_select_route_mode(&route, SubnetAcceptMode::Via6));
                assert!(
                    route_preflight_notes(&route)
                        .iter()
                        .any(|n| n.contains("可使用 4via6"))
                );
            }
            route.via6_preflight.block(
                SubnetRouteBlockReason::LocalOverlap,
                vec!["fd12:3456:789a::/48".into()],
            );
            assert!(!can_select_route_mode(&route, SubnetAcceptMode::Via6));
            let notes = route_preflight_notes(&route).join(" ");
            assert!(
                notes.contains(&route.via6_prefix)
                    && notes.contains("物理 IPv6")
                    && notes.contains("fd12:3456:789a::/48")
            );
            assert!(!notes.contains("可使用 4via6"));

            route.bare_ipv4_preflight = SubnetRoutePreflightDto::Available;
            route.local_accepted = true;
            route.accept_mode = Some(SubnetAcceptMode::Via6);
            route.blocked_reason = Some(SubnetRouteBlockReason::LocalOverlap);
            assert!(can_select_route_mode(&route, SubnetAcceptMode::BareIpv4));
            route.via6_preflight = SubnetRoutePreflightDto::Available;
            assert!(!can_select_route_mode(&route, SubnetAcceptMode::Via6));
        }

        #[test]
        fn colliding_site_ids_name_the_other_route_once() {
            let mut route = office_route();
            for mode in [&mut route.bare_ipv4_preflight, &mut route.via6_preflight] {
                mode.block(
                    SubnetRouteBlockReason::SiteIdCollision,
                    vec!["branch".into()],
                );
            }
            assert_eq!(
                route_preflight_notes(&route),
                ["站点 ID 7 与路由 branch 冲突，两种模式均不可用。"]
            );
            assert!(!can_select_route_mode(&route, SubnetAcceptMode::BareIpv4));
            assert!(!can_select_route_mode(&route, SubnetAcceptMode::Via6));
        }

        #[test]
        fn port_rules_require_tcp_or_udp_and_an_ordered_nonzero_range() {
            assert_eq!(parse_acl_selector(None, "").unwrap().port_start, None);
            let rule = parse_acl_selector(Some(VirtualNetworkProto::Tcp), "443").unwrap();
            assert_eq!((rule.port_start, rule.port_end), (Some(443), Some(443)));
            let rule = parse_acl_selector(Some(VirtualNetworkProto::Udp), "8000-8100").unwrap();
            assert_eq!((rule.port_start, rule.port_end), (Some(8000), Some(8100)));
            assert!(parse_acl_selector(Some(VirtualNetworkProto::Icmp), "443").is_err());
            assert!(parse_acl_selector(Some(VirtualNetworkProto::Tcp), "8100-8000").is_err());
            assert!(parse_acl_selector(Some(VirtualNetworkProto::Tcp), "0").is_err());
        }

        #[test]
        fn all_expands_to_current_members_other_than_the_provider() {
            let provider = VerifyingKeyId::from_bytes([1; 32]);
            let peer = VerifyingKeyId::from_bytes([2; 32]);
            let snapshot = Snapshot {
                devices: [provider, peer]
                    .into_iter()
                    .map(|key| Device {
                        id: key.to_string(),
                        display_name: None,
                        own: key == provider,
                        administrator: false,
                    })
                    .collect(),
                ..Snapshot::default()
            };
            assert_eq!(rule_peers(&snapshot, provider, "all").unwrap(), vec![peer]);
            assert!(rule_peers(&snapshot, provider, &provider.to_string()).is_err());
        }
    }
}

#[cfg(any(feature = "host-runtime", test))]
pub(super) fn guest_error_message(
    code: miocube_types::host_ipc::LocalApiErrorCode,
) -> Option<&'static str> {
    use miocube_types::host_ipc::LocalApiErrorCode as Code;

    match code {
        Code::PermissionDenied => Some("无权管理访客邀请，请检查本机权限和服务的访客共享规则。"),
        Code::InvalidArgument => Some("访客邀请参数无效，请检查备注、服务和有效期。"),
        Code::NotFound => Some("找不到这份访客邀请，请刷新访客列表。"),
        _ => None,
    }
}

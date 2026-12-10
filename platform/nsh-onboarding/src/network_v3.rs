//! Network governance, scoped invitations, and the member data relay.

use std::{
    cell::RefCell,
    rc::Rc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use miocube_types::device::DeviceAction;
use nsh_core::{
    element::{clipboard_string, dynamic, each, set_interval, when},
    prelude::*,
};

use crate::{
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
        ButtonVariant, Tone, UiPalette, action_button, badge, card, copy_local_only_secret,
        empty_state, grouped_node_id, inline_note, modal_backdrop_card, section_header, short_node_id,
        tab_button,
    },
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NetworkTab {
    #[default]
    Members,
    Invites,
    Relay,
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
    let count = computed(move || state.with(|s| s.requests.len()));
    let mut tabs = button_row()
        .gap(px(12.0))
        .p(px(2.0))
        .rounded(px(7.0))
        .bg(p.bg_subtle);
    for (key, label) in [
        (NetworkTab::Members, "成员与审批"),
        (NetworkTab::Invites, "入网码与访客"),
        (NetworkTab::Relay, "中继与连接"),
        (NetworkTab::Recovery, "安全与恢复"),
    ] {
        tabs = tabs.child(dynamic(move || {
            tab_button(
                label,
                tab.get() == key,
                (key == NetworkTab::Members).then(|| count.get()),
                move || tab.set(key),
                p,
            )
        }));
    }

    view()
        .w_full()
        .flex_col()
        .gap(px(16.0))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(icon_view(UiIcon::Network, 20.0, p.accent))
                .child(
                    text("网络与权限")
                        .text_size(px(18.0))
                        .font_weight(FontWeight::SEMIBOLD),
                ),
        )
        .child(tabs.self_start())
        .child(operation_message(state, p))
        .child(dynamic(move || match tab.get() {
            NetworkTab::Members => members(state, send.clone(), qr, p),
            NetworkTab::Invites => timed_invites(state, send.clone(), p),
            NetworkTab::Relay => relay(state, send.clone(), p),
            NetworkTab::Recovery => {
                let send = send.clone();
                recovery_view(state, move |action| send(action), p)
            }
        }))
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

fn members(state: Signal<Snapshot>, send: Dispatch, qr: QrCallbacks, p: UiPalette) -> AnyElement {
    let requests = computed(move || state.with(|s| s.requests.clone()));
    let devices = computed(move || state.with(|s| s.devices.clone()));
    let administrator = computed(move || state.with(|s| s.administrator));
    let manage = signal(None::<(String, DeviceAction)>);
    let invite = signal(false);
    let pairing = signal(String::new());
    let send_invite = send.clone();
    let send_pairing = send.clone();
    let send_approval = send.clone();

    view()
        .flex_col()
        .gap(px(16.0))
        .child(when(
            move || administrator.get(),
            move || {
                let send = send_invite.clone();
                action_button(
                    "邀请 / 分享",
                    ButtonVariant::Primary,
                    true,
                    move || {
                        invite.set(true);
                        send(Action::Invite);
                    },
                    p,
                )
                .self_start()
            },
        ))
        .child(when(
            move || administrator.get() && !requests.with(Vec::is_empty),
            move || {
                let send = send_approval.clone();
                view()
                    .flex_col()
                    .gap(px(10.0))
                    .child(section_header("待审批", None, p))
                    .child(each(
                        requests,
                        |r| (r.applicant.clone(), r.id.clone()),
                        move |request, _| pending_card(request, send.clone(), p),
                    ))
            },
        ))
        .child(section_header("成员设备", None, p))
        .child(when(
            move || devices.with(Vec::is_empty),
            move || empty_state("暂无成员设备", "成员名单就绪后将在这里显示。", p),
        ))
        .child(each(
            devices,
            |device| device.id.clone(),
            move |device, _| member_card(state, device, manage, p),
        ))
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

fn pending_card(request: ReadSignal<PendingRequest>, send: Dispatch, p: UiPalette) -> View {
    let applicant = request.with_untracked(|r| r.applicant.clone());
    let approve = send.clone();
    card(p)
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
        .child(text("请与申请人核对完整节点 ID。批准不会开启任何共享权限。").text_color(p.text_2))
        .child(
            button_row()
                .child(action_button(
                    "批准加入",
                    ButtonVariant::Primary,
                    true,
                    move || {
                        request.with_untracked(|r| {
                            approve(Action::Decide(r.applicant.clone(), r.id.clone(), true))
                        })
                    },
                    p,
                ))
                .child(action_button(
                    "拒绝",
                    ButtonVariant::Danger,
                    true,
                    move || {
                        request.with_untracked(|r| {
                            send(Action::Decide(r.applicant.clone(), r.id.clone(), false))
                        })
                    },
                    p,
                )),
        )
}

fn member_card(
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
                !own && s.administrator && s.holds_genesis,
                !own && s.administrator && (s.holds_genesis || !target_admin),
                target_admin,
            )
        })
    });
    card(p)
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
        .child(node_id_disclosure(id, p))
        .child(dynamic(move || {
            let (can_change_role, can_remove, target_admin) = permissions.get();
            let role = if target_admin {
                DeviceAction::DemoteAdministrator
            } else {
                DeviceAction::AppointAdministrator
            };
            let role_id = manage_target.clone();
            let remove_id = manage_target.clone();
            (can_change_role || can_remove).then(|| {
                button_row()
                    .child(can_change_role.then(|| {
                        action_button(
                            management_label(role),
                            ButtonVariant::Secondary,
                            true,
                            move || manage.set(Some((role_id.clone(), role))),
                            p,
                        )
                    }))
                    .child(can_remove.then(|| {
                        action_button(
                            "移除设备",
                            ButtonVariant::Danger,
                            true,
                            move || {
                                manage.set(Some((remove_id.clone(), DeviceAction::RemoveMember)))
                            },
                            p,
                        )
                    }))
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
    modal_backdrop_card(title, close, p)
        .child(section_header(
            target.display_name.as_deref().unwrap_or("未命名设备"),
            None,
            p,
        ))
        .child(text(grouped_node_id(&id)).font_family("Consolas, monospace"))
        .child(inline_note(
            if genesis {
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
                    if genesis {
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
                                && (!genesis || s.holds_genesis)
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
                            pairing.set(clipboard_string().await);
                        });
                    },
                    p,
                ))
                .child(
                    qr.decode.map(|decode| {
                        load_qr_button(pairing, error, decode, "miopunch://pair/", p)
                    }),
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
                    pairing.set(String::new());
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
    let precodes = computed(move || features.with(|f| f.as_ref().and_then(|f| f.precodes.clone())));
    let guests = computed(move || features.with(|f| f.as_ref().and_then(|f| f.guests.clone())));
    let open = signal(None::<bool>); // true: precode; false: guest
    let now = signal(now_ms());
    set_interval(Duration::from_secs(30), move || now.set(now_ms()));
    let revoke_precode = send.clone();
    let revoke_guest = send.clone();

    view()
        .flex_col()
        .gap(px(16.0))
        .child(one_shot_banner(state, send.clone(), p))
        .child(
            card(p)
                .child(section_header("免审批入网码", None, p))
                .child(when(
                    move || precodes.with(Option::is_some) && state.with(|s| s.administrator),
                    move || {
                        action_button(
                            "创建入网码",
                            ButtonVariant::Primary,
                            true,
                            move || open.set(Some(true)),
                            p,
                        )
                        .self_start()
                    },
                ))
                .child(dynamic(move || {
                    precodes.with(|list| match list {
                        None => Some(inline_note("本机尚未提供入网码信息。", Tone::Neutral, p)),
                        Some(list) if list.is_empty() => {
                            Some(inline_note("暂无入网码。", Tone::Neutral, p))
                        }
                        _ => None,
                    })
                }))
                .child(each(
                    move || precodes.get().unwrap_or_default(),
                    |c| c.id,
                    move |code, _| precode_row(state, code, now, revoke_precode.clone(), p),
                )),
        )
        .child(
            card(p)
                .child(section_header("限时访客分享", None, p))
                .child(when(
                    move || guests.with(Option::is_some),
                    move || {
                        action_button(
                            "创建访客链接",
                            ButtonVariant::Secondary,
                            true,
                            move || open.set(Some(false)),
                            p,
                        )
                        .self_start()
                    },
                ))
                .child(dynamic(move || {
                    guests.with(|list| match list {
                        None => Some(inline_note("本机尚未提供访客信息。", Tone::Neutral, p)),
                        Some(list) if list.is_empty() => {
                            Some(inline_note("暂无限时访客链接。", Tone::Neutral, p))
                        }
                        _ => None,
                    })
                }))
                .child(each(
                    move || guests.get().unwrap_or_default(),
                    |g| g.id,
                    move |guest, _| guest_row(guest, now, revoke_guest.clone(), p),
                )),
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
        crate::ui_kit::surface_box(p)
            .child(
                button_row()
                    .child(
                        text(masked_label(&code.id.to_string())).font_family("Consolas, monospace"),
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
                .text_color(p.text_2),
            )
            .child(can_revoke.then(|| {
                action_button(
                    "吊销",
                    ButtonVariant::Danger,
                    true,
                    move || send(Action::RevokePrecode { id: code.id }),
                    p,
                )
                .self_start()
            }))
    })
}

fn guest_row(
    guest: ReadSignal<GuestSummary>,
    now: Signal<u64>,
    send: Dispatch,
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
        crate::ui_kit::surface_box(p)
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
                .text_color(p.text_2),
            )
            .child(guest.node.map(|node| {
                text(format!("访客设备：{}", short_node_id(&node.to_string()))).text_color(p.text_2)
            }))
            .child((!expired && !guest.ended).then(|| {
                action_button(
                    "立即撤销",
                    ButtonVariant::Danger,
                    true,
                    move || send(Action::RevokeGuest { id: guest.id }),
                    p,
                )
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
                        if state.with_untracked(|s| {
                            s.administrator
                                && s.host_features
                                    .as_ref()
                                    .is_some_and(|f| f.precodes.is_some())
                        }) {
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
                    AclService::DesktopInput | AclService::DesktopStream => false,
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
                                action_button(
                                    if copied.get() == Some(Ok(())) {
                                        "已复制 · 再次复制"
                                    } else {
                                        copy_label
                                    },
                                    ButtonVariant::Primary,
                                    true,
                                    move || {
                                        if let Some(secret) = secret.borrow().as_ref() {
                                            copied.set(Some(copy_local_only_secret(secret.as_str())));
                                        }
                                    },
                                    p,
                                )
                            }))
                            .child(action_button(
                                "收起",
                                ButtonVariant::Ghost,
                                true,
                                move || {
                                    drop(dismiss.borrow_mut().take());
                                    open.set(false);
                                    send(Action::ClearOneShotSecret);
                                },
                                p,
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

    card(p)
        .child(section_header("成员数据中继", None, p))
        .child(
            text("直连不可用时，可通过中继连接成员设备。关闭后，依赖中继的设备可能无法连接。")
                .text_color(p.text_2),
        )
        .child(control)
        .into_element()
}

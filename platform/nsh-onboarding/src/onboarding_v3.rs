//! Setup gallery and lifecycle screens. Stage comes from the running host.

use std::rc::Rc;

use nsh_core::{
    element::{self, ImageSrc, clipboard_string, dynamic, pick_paths, set_clipboard, when},
    file_dialog::{FileFilter, OpenDialog},
    prelude::*,
};

use crate::{
    Ui, is_guest_link,
    node::{Action, RuntimeMode, Snapshot, Stage},
    recovery_v3::{
        Dispatch, button_row, gallery_icon, offline_verification, recovery_save_view, text_field,
    },
    ui_icons::UiIcon,
    ui_kit::{
        ButtonVariant, Tone, UiPalette, action_button, badge, card, copy_local_only_secret,
        grouped_node_id, inline_note, link_button, segmented_bar, short_node_id, surface_box,
        tab_button,
    },
};

/// Optional reuse of the shell's real QR encoder and decoder.
#[derive(Clone, Copy, Default)]
pub struct QrCallbacks {
    pub image: Option<fn(&str) -> Option<ImageSrc>>,
    pub decode: Option<fn(usize, usize, &[u8]) -> Option<String>>,
}

#[derive(Clone, Copy, PartialEq)]
enum JoinMode {
    Invitation,
    Pairing,
    Precode,
    Guest,
}

const GUEST_ACCESS_GUIDANCE: &str = "此工作台无法打开访客服务。请在支持访客访问的客户端中打开链接，或通过独立节点的 LocalAPI 兑换。";

fn join_link_mode(link: &str) -> JoinMode {
    if is_guest_link(link) {
        JoinMode::Guest
    } else if has_precode(link) {
        JoinMode::Precode
    } else {
        JoinMode::Invitation
    }
}

fn has_precode(link: &str) -> bool {
    #[cfg(feature = "host-runtime")]
    return miocube_native::native_client::ClientInvitation::decode(link.as_bytes())
        .and_then(|invitation| invitation.precode_bytes())
        .is_ok_and(|code| code.is_some());

    #[cfg(not(feature = "host-runtime"))]
    {
        let _ = link;
        false
    }
}

/// Includes a lost service connection even when the last observed stage was
/// Ready. The shell can also retain the gallery after a join to show completion.
pub fn needs_onboarding(snapshot: &Snapshot) -> bool {
    snapshot.stage != Stage::Ready
        || service_reconnecting(&snapshot.runtime_mode)
        || !has_local_member(snapshot)
}

fn has_local_member(snapshot: &Snapshot) -> bool {
    snapshot.devices.iter().any(|device| device.own)
}

/// Mount for pre-active and exceptional stages. After Contacting/AwaitingApproval/Saving → Ready,
/// keep this screen mounted until the user calls `on_enter` via its button.
pub(super) fn onboarding_view(
    ui: Ui,
    on_enter: impl Fn() + 'static,
    qr: QrCallbacks,
    p: UiPalette,
) -> AnyElement {
    let state = ui.state;
    let dispatch = ui.dispatch();
    let enter: Rc<dyn Fn()> = Rc::new(on_enter);
    let alias = signal(String::new());
    let stage = computed(move || {
        state.with(|s| {
            (
                s.stage.clone(),
                service_reconnecting(&s.runtime_mode),
                has_local_member(s),
            )
        })
    });

    view()
        .w_full()
        .flex_1()
        .bg(p.bg_canvas)
        .child(
            scroll().flex_1().child(
                view()
                    .flex_col()
                    .min_h(relative(1.0))
                    .items_center()
                    .justify_center()
                    .px(px(20.0))
                    .py(px(28.0))
                    .child(
                        card(p)
                            .w_full()
                            .max_w(px(520.0))
                            .rounded(px(14.0))
                            .p(px(28.0))
                            .gap(px(16.0))
                            .child(dynamic(move || {
                                let (stage, reconnecting, member) = stage.get();
                                let send = dispatch.clone();
                                if reconnecting {
                                    return reconnect_card(send, p);
                                }
                                match stage {
                                    Stage::New => {
                                        welcome(state, alias, ui.delivered_join_link, send, qr, p)
                                    }
                                    Stage::Recovery => recovery_required(state, send, p),
                                    Stage::RestoringAuthorization => gallery_header(
                                        UiIcon::Shield,
                                        "正在核对换机授权",
                                        Some("请让网络中的另一台成员设备保持在线。核对完成前，暂时无法使用服务或审批加入申请。"),
                                        p,
                                    )
                                    .into_element(),
                                    Stage::Pairing => pairing(state, send, qr, p),
                                    Stage::Contacting | Stage::AwaitingApproval | Stage::Saving => {
                                        joining(state, stage, send, p)
                                    }
                                    Stage::Ready if member => joined(enter.clone(), p),
                                    // The host can report Ready for a guest without
                                    // carrying the guest's provider, scope or expiry.
                                    Stage::Ready => gallery_header(
                                        UiIcon::Lock,
                                        "成员工作台不可用",
                                        Some(GUEST_ACCESS_GUIDANCE),
                                        p,
                                    )
                                    .into_element(),
                                    other => exceptional(ui, other, send, p),
                                }
                            }))
                            .child(host_feedback(state, p)),
                    ),
            ),
        )
        .into_element()
}

fn service_reconnecting(mode: &RuntimeMode) -> bool {
    matches!(
        mode,
        RuntimeMode::ServiceAttached {
            pipe_connected: false,
            ..
        }
    )
}

fn welcome(
    state: Signal<Snapshot>,
    alias: Signal<String>,
    delivered_link: Signal<Option<String>>,
    send: Dispatch,
    qr: QrCallbacks,
    p: UiPalette,
) -> AnyElement {
    let initial_link = delivered_link.get_untracked();
    let join = signal(initial_link.is_some());
    let mode = signal(
        initial_link
            .as_deref()
            .map_or(JoinMode::Invitation, join_link_mode),
    );
    let invite = signal(initial_link.unwrap_or_default());
    let disclose = signal(false);
    let tabs = move || {
        segmented_bar(p)
            .self_start()
            .child(tab_button(
                "创建新私有网",
                !join.get(),
                None,
                move || join.set(false),
                p,
            ))
            .child(tab_button(
                "加入网络",
                join.get(),
                None,
                move || join.set(true),
                p,
            ))
    };
    // Only shell delivery selects a mode automatically; editing this form's draft never does.
    effect(move || {
        if let Some(link) = delivered_link.get() {
            element::batch(|| {
                delivered_link.set(None);
                mode.set(join_link_mode(&link));
                invite.set(link);
                join.set(true);
            });
        }
    });
    let send_form = send.clone();
    gallery_header(UiIcon::Network, "欢迎使用 MioCube", Some("创建私有网，或将这台设备加入已有私有网。"), p)
        .child(dynamic(tabs))
        .child(text_field("本机名称", "留空则使用系统设备名", alias, p))
        .child(dynamic(move || {
            let send = send_form.clone();
            if join.get() {
                join_form(alias, invite, mode, send, qr, p)
            } else {
                view()
                    .flex_col()
                    .gap(px(10.0))
                    .child(text("创建后，本机负责管理这个私有网。请先保存恢复卡，再进入工作台。").text_color(p.text_2))
                    .child(action_button("创建私有网", ButtonVariant::Primary, true, move || {
                        send(Action::Create(alias.get_untracked().trim().to_owned()));
                    }, p).self_start())
            }
        }))
        .child(view()
            .border_t_1().border_color(p.border).pt(px(12.0))
            .flex_row().flex_wrap().items_center().justify_between().gap(px(8.0))
            .child(dynamic(move || link_button(
                if disclose.get() { "收起默认权限说明" } else { "查看默认权限" },
                p.accent, p, move || disclose.set(!disclose.get_untracked()),
            )))
            .child(offline_verification(state, send, p)))
        .child(when(move || disclose.get(), move || inline_note(
            "加入私有网不会自动开启文件接收、剪贴板、键鼠或桌面共享。只有设备主人主动开启并授权后，其他设备才能使用。", Tone::Neutral, p,
        )))
        .into_element()
}

fn join_form(
    alias: Signal<String>,
    invite: Signal<String>,
    mode: Signal<JoinMode>,
    send: Dispatch,
    qr: QrCallbacks,
    p: UiPalette,
) -> View {
    let mut modes = button_row();
    for (key, label) in [
        (JoinMode::Invitation, "邀请链接"),
        (JoinMode::Pairing, "配对码"),
        (JoinMode::Precode, "入网码"),
        (JoinMode::Guest, "访客链接"),
    ] {
        modes = modes.child(dynamic(move || {
            tab_button(label, mode.get() == key, None, move || mode.set(key), p)
        }));
    }

    view()
        .flex_col()
        .gap(px(10.0))
        .child(modes)
        .child(dynamic(move || {
            let send = send.clone();
            match mode.get() {
                JoinMode::Pairing => view()
                    .flex_col()
                    .gap(px(10.0))
                    .child(
                        text("出示本机配对二维码，让管理员设备扫码并送达邀请。")
                            .text_color(p.text_2),
                    )
                    .child(
                        action_button(
                            "显示配对二维码",
                            ButtonVariant::Primary,
                            true,
                            move || {
                                send(Action::Pair(alias.get_untracked().trim().to_owned()));
                            },
                            p,
                        )
                        .self_start(),
                    ),
                selected => {
                    let precode = selected == JoinMode::Precode;
                    let guest = selected == JoinMode::Guest;
                    let error = signal(String::new());
                    let guest_guidance = computed(move || {
                        guest || (!precode && invite.with(|draft| is_guest_link(draft)))
                    });
                    effect(move || {
                        invite.with(|_| ());
                        error.set(String::new());
                    });
                    view()
                        .flex_col()
                        .gap(px(10.0))
                        .child(text_field(
                            if guest {
                                "完整访客链接"
                            } else if precode {
                                "免审批入网码"
                            } else {
                                "完整邀请链接"
                            },
                            if guest {
                                "粘贴服务提供方分享的访客链接"
                            } else if precode {
                                "粘贴管理员提供的完整入网码"
                            } else {
                                "粘贴管理员分享的邀请链接"
                            },
                            invite,
                            p,
                        ))
                        .child(
                            button_row()
                                .child(action_button(
                                    "从剪贴板粘贴",
                                    ButtonVariant::Secondary,
                                    true,
                                    move || {
                                        spawn(async move {
                                            let value = clipboard_string().await;
                                            let link = received_link(&value);
                                            if selected == JoinMode::Invitation && is_guest_link(&link) {
                                                mode.set(JoinMode::Guest);
                                            }
                                            invite.set(link);
                                        });
                                    },
                                    p,
                                ))
                                .child(qr.decode.map(|decode| {
                                    let prefix = if guest { "miocube://guest/" } else { "miocube://invite/" };
                                    load_qr_button(invite, error, decode, prefix, p)
                                }))
                                .child(camera_button(error, p)),
                        )
                        .child(when(guest_guidance, move || {
                            inline_note(GUEST_ACCESS_GUIDANCE, Tone::Blue, p)
                        }))
                        .child(dynamic(move || {
                            let error = error.get();
                            (!error.is_empty()).then(|| inline_note(error, Tone::Red, p))
                        }))
                        .child(when(move || !guest_guidance.get(), move || {
                            let send = send.clone();
                            action_button(
                                if precode { "兑换入网码" } else { "申请加入" },
                                ButtonVariant::Primary,
                                true,
                                move || {
                                    let code = received_link(&invite.get_untracked());
                                    if precode && !has_precode(&code) {
                                        error.set("此链接不含有效的免审批入网码。请粘贴管理员提供的完整入网码。".into());
                                        return;
                                    }
                                    invite.set(String::new());
                                    send(Action::Join {
                                        invitation: code.into(),
                                        alias: alias.get_untracked().trim().to_owned(),
                                        precode,
                                    });
                                },
                                p,
                            )
                            .disabled(move || invite.with(|value| value.trim().is_empty()))
                            .self_start()
                        }))
                }
            }
        }))
}

fn recovery_required(state: Signal<Snapshot>, send: Dispatch, p: UiPalette) -> AnyElement {
    gallery_header(UiIcon::Key, "私有网已就绪 · 请存好你的恢复钥匙", None, p)
        .child(recovery_save_view(
            state,
            move |action| send(action),
            true,
            p,
        ))
        .into_element()
}

fn pairing(state: Signal<Snapshot>, send: Dispatch, qr: QrCallbacks, p: UiPalette) -> AnyElement {
    let code = computed(move || {
        state.with(|s| {
            if s.service_access_tier
                .is_some_and(|tier| tier != miocube_types::host_ipc::LocalApiAccessTier::Admin)
            {
                None
            } else {
                Some(s.code.clone())
            }
        })
    });
    gallery_header(
        UiIcon::Qr,
        "配对新设备",
        Some("请让管理员扫描配对二维码，或把完整配对信息发给对方。"),
        p,
    )
    .child(steps(0, p))
    .child(dynamic(move || match code.get() {
        None => inline_note("配对信息仅本机管理员可查看。", Tone::Blue, p),
        Some(code) if code.is_empty() => inline_note("正在准备配对信息…", Tone::Blue, p),
        Some(code) => invitation_code(&code, "复制配对码", qr, p),
    }))
    .child(
        action_button(
            "取消配对",
            ButtonVariant::Secondary,
            true,
            move || send(Action::CancelPair),
            p,
        )
        .self_start(),
    )
    .into_element()
}

fn joining(state: Signal<Snapshot>, stage: Stage, send: Dispatch, p: UiPalette) -> AnyElement {
    let (step, icon, title, detail) = match stage {
        Stage::Contacting => (
            0,
            UiIcon::Link,
            "正在联系邀请设备",
            "请保持联网。只有申请实际送达后，才会进入等待审批。",
        ),
        Stage::AwaitingApproval => (
            1,
            UiIcon::Shield,
            "等待管理员批准",
            "申请已送达。你可以更新本机名称，申请和节点身份不会改变。",
        ),
        Stage::Saving => (
            2,
            UiIcon::Lock,
            "正在完成加入",
            "正在验证并保存入网资料；保存完成后才会进入工作台。",
        ),
        _ => unreachable!("only joining stages enter this gallery"),
    };
    let mut body = gallery_header(icon, title, Some(detail), p).child(steps(step, p));
    if stage != Stage::Saving {
        body = body
            .child(local_identity(state, p))
            .child(rename(state, send.clone(), p));
    }
    body.into_element()
}

fn rename(state: Signal<Snapshot>, send: Dispatch, p: UiPalette) -> AnyElement {
    let editing = signal(false);
    let alias = signal(String::new());
    view()
        .flex_col()
        .gap(px(8.0))
        .child(dynamic(move || {
            let send = send.clone();
            if editing.get() {
                let set_name = send.clone();
                view()
                    .flex_col()
                    .gap(px(8.0))
                    .child(text_field("更新本机名称", "输入新名称", alias, p))
                    .child(
                        button_row()
                            .child(dynamic(move || {
                                let send = set_name.clone();
                                action_button(
                                    "保存名称",
                                    ButtonVariant::Primary,
                                    !alias.with(|a| a.trim().is_empty()),
                                    move || {
                                        send(Action::SaveAlias(
                                            alias.get_untracked().trim().to_owned(),
                                        ));
                                        editing.set(false);
                                    },
                                    p,
                                )
                            }))
                            .child(action_button(
                                "使用系统名称",
                                ButtonVariant::Secondary,
                                true,
                                move || {
                                    send(Action::UseSystemName);
                                    editing.set(false);
                                },
                                p,
                            ))
                            .child(action_button(
                                "取消编辑",
                                ButtonVariant::Ghost,
                                true,
                                move || editing.set(false),
                                p,
                            )),
                    )
            } else {
                view().child(
                    action_button(
                        "更新名称",
                        ButtonVariant::Secondary,
                        true,
                        move || {
                            alias
                                .set(state.with_untracked(|s| {
                                    s.display_name.clone().unwrap_or_default()
                                }));
                            editing.set(true);
                        },
                        p,
                    )
                    .self_start(),
                )
            }
        }))
        .into_element()
}

fn joined(on_enter: Rc<dyn Fn()>, p: UiPalette) -> AnyElement {
    gallery_header(
        UiIcon::Check,
        "已加入私有网",
        Some("本机已保存入网资料，可以进入工作台。"),
        p,
    )
    .child(steps(3, p))
    .child(
        action_button(
            "进入 MioCube 工作台",
            ButtonVariant::Primary,
            true,
            move || on_enter(),
            p,
        )
        .self_start(),
    )
    .into_element()
}

fn reconnect_card(send: Dispatch, p: UiPalette) -> AnyElement {
    let retry = send.clone();
    let controls = button_row().child(action_button(
        "立即重连",
        ButtonVariant::Primary,
        true,
        move || retry(Action::Retry),
        p,
    ));
    #[cfg(windows)]
    let controls = controls.child(action_button(
        "启动后台服务（需要管理员）",
        ButtonVariant::Secondary,
        true,
        move || send(Action::ControlBackgroundService(true)),
        p,
    ));
    gallery_header(
        UiIcon::Refresh,
        "正在重新连接后台服务",
        Some("界面无法连接到后台服务。如服务已停止，请先启动后台服务。"),
        p,
    )
    .child(controls)
    .into_element()
}

fn exceptional(ui: Ui, stage: Stage, send: Dispatch, p: UiPalette) -> AnyElement {
    let state = ui.state;
    match stage {
        Stage::Starting => gallery_header(
            UiIcon::Refresh,
            "正在打开节点",
            Some("正在读取本机状态，请稍候。"),
            p,
        )
        .into_element(),
        Stage::Unavailable => gallery_header(
            UiIcon::Warning,
            "当前无法打开节点",
            Some("请检查下方的状态信息。问题排除后可重新打开 MioCube。"),
            p,
        )
        .child(offline_verification(state, send, p))
        .into_element(),
        Stage::Down => {
            let paused = computed(move || state.with(|s| s.network_paused));
            dynamic(move || {
                gallery_header(
                    UiIcon::Pause,
                    if paused.get() {
                        "联网已暂停"
                    } else {
                        "MioCube 节点已停止"
                    },
                    Some("本机文件、身份和配置保持原样。"),
                    p,
                )
                .child(
                    action_button(
                        if paused.get() {
                            "恢复联网"
                        } else {
                            "重新上线"
                        },
                        ButtonVariant::Primary,
                        true,
                        {
                            let send = send.clone();
                            move || send(Action::ResumeNetwork)
                        },
                        p,
                    )
                    .self_start(),
                )
                .child(
                    paused
                        .get()
                        .then(|| crate::settings_v3::netcheck_panel(ui, ui.netcheck_expanded)),
                )
            })
        }
        Stage::Rejected => dynamic(move || {
            let attached = state.with(|s| s.runtime_mode.is_service_attached());
            let can_retry = !attached
                || state.with(|s| {
                    s.service_access_tier
                        == Some(miocube_types::host_ipc::LocalApiAccessTier::Admin)
                });
            let daemon = attached && cfg!(all(target_os = "linux", feature = "linux-gui"));
            let detail = if !can_retry {
                "管理员已拒绝本次申请。请由本机管理员重新申请。"
            } else if daemon {
                "管理员已拒绝本次申请。请在同一守护进程上运行 miocube reapply 重新申请。"
            } else {
                "管理员已拒绝本次申请。重新申请会发起新请求，宿主将自动联系管理员。"
            };
            let send = send.clone();
            gallery_header(UiIcon::Warning, "加入申请未获批准", None, p)
                .child(inline_note(detail, Tone::Red, p))
                .child((can_retry && !daemon).then(|| {
                    action_button(
                        "重新申请",
                        ButtonVariant::Secondary,
                        true,
                        move || send(Action::Retry),
                        p,
                    )
                    .self_start()
                }))
        }),
        Stage::Removed => {
            let retry = send.clone();
            gallery_header(
                UiIcon::Shield,
                "本机已退出或被移出私有网",
                Some("本机已没有原私有网的成员资格。已保存的文件不受影响。"),
                p,
            )
            .child(local_identity(state, p))
            .child(
                action_button(
                    "重新申请加入原私有网",
                    ButtonVariant::Secondary,
                    true,
                    move || retry(Action::Retry),
                    p,
                )
                .self_start(),
            )
            .child(offline_verification(state, send, p))
            .into_element()
        }
        Stage::GuestEnded => gallery_header(
            UiIcon::Lock,
            "访客访问已结束",
            Some("本次链接的访问权限已终止。如需再次访问，请联系分享者。"),
            p,
        )
        .into_element(),
        _ => unreachable!("other stages have their own gallery"),
    }
}

fn local_identity(state: Signal<Snapshot>, p: UiPalette) -> AnyElement {
    let local = computed(move || state.with(|s| s.devices.iter().find(|d| d.own).cloned()));
    dynamic(move || {
        if let Some(device) = local.get() {
            surface_box(p)
                .child(text(device.display_name.unwrap_or_else(|| "本机".into())))
                .child(node_id_disclosure(device.id, p))
        } else {
            inline_note("当前尚无法读取本机完整节点 ID。", Tone::Neutral, p)
        }
    })
}

fn gallery_header(
    icon: UiIcon,
    title: &'static str,
    detail: Option<&'static str>,
    p: UiPalette,
) -> View {
    view()
        .flex_col()
        .gap(px(12.0))
        .child(gallery_icon(icon, p))
        .child(
            text(title)
                .text_size(px(20.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text_1),
        )
        .child(detail.map(|line| text(line).text_color(p.text_2)))
}

fn steps(active: usize, p: UiPalette) -> View {
    let mut row = button_row();
    for (step, title) in ["1. 联系中", "2. 等待批准", "3. 完成加入", "4. 已加入"]
        .into_iter()
        .enumerate()
    {
        let tone = if step == active {
            Tone::Blue
        } else if step < active {
            Tone::Green
        } else {
            Tone::Neutral
        };
        row = row.child(
            view()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child((step != 0).then(|| text("→").text_color(p.text_3).accessible(false)))
                .child(badge(title, tone, p)),
        );
    }
    row
}

fn host_feedback(state: Signal<Snapshot>, p: UiPalette) -> AnyElement {
    let feedback = computed(move || {
        state.with(|s| {
            let error = s.last_error.as_ref().or(s.service_last_error.as_ref());
            if !s.message.is_empty() {
                (
                    s.message.clone(),
                    if error.is_some_and(|e| e.text == s.message) {
                        Tone::Red
                    } else {
                        Tone::Blue
                    },
                )
            } else if let Some(error) = error {
                (error.text.clone(), Tone::Red)
            } else {
                (String::new(), Tone::Neutral)
            }
        })
    });
    dynamic(move || {
        let (message, tone) = feedback.get();
        (!message.is_empty())
            .then(|| inline_note(crate::sanitize_diagnostic_text(&message), tone, p))
    })
}

pub(super) fn node_id_disclosure(id: String, p: UiPalette) -> View {
    let open = signal(false);
    let copied = signal(false);
    let short = short_node_id(&id);
    view()
        .flex_col()
        .gap(px(6.0))
        .child(
            button_row()
                .child(
                    text(format!("节点 ID：{short}"))
                        .font_family("Consolas, monospace")
                        .text_color(p.text_2),
                )
                .child(dynamic(move || {
                    action_button(
                        if open.get() {
                            "收起节点 ID"
                        } else {
                            "展开完整节点 ID"
                        },
                        ButtonVariant::Ghost,
                        true,
                        move || open.set(!open.get_untracked()),
                        p,
                    )
                })),
        )
        .child(when(
            move || open.get(),
            move || {
                let original = id.clone();
                let grouped = grouped_node_id(&id);
                surface_box(p)
                    .child(
                        text(grouped)
                            .min_w(px(0.0))
                            .font_family("Consolas, monospace"),
                    )
                    .child(dynamic(move || {
                        let original = original.clone();
                        action_button(
                            if copied.get() {
                                "已复制节点 ID"
                            } else {
                                "复制完整节点 ID"
                            },
                            ButtonVariant::Secondary,
                            true,
                            move || {
                                set_clipboard(original.clone());
                                copied.set(true);
                            },
                            p,
                        )
                        .self_start()
                    }))
            },
        ))
}

pub(super) fn invitation_code(
    code: &str,
    copy_label: &'static str,
    qr: QrCallbacks,
    p: UiPalette,
) -> View {
    let render = qr.image.and_then(|image| image(code));
    let shareable = miocube_types::host_ipc::LocalApiSecret::from(code.to_owned());
    let copied = signal(None::<Result<(), &'static str>>);
    surface_box(p)
        .items_start()
        .child(render.map(|src| {
            image(src)
                .w(px(224.0))
                .max_w(relative(1.0))
                .aspect_ratio(1.0)
                .label("配对或邀请二维码")
        }))
        .child(dynamic(move || {
            let code = shareable.clone();
            action_button(
                if copied.get() == Some(Ok(())) {
                    "已复制完整信息"
                } else {
                    copy_label
                },
                ButtonVariant::Secondary,
                true,
                move || copied.set(Some(copy_local_only_secret(&code))),
                p,
            )
        }))
        .child(dynamic(move || {
            copied
                .get()
                .and_then(Result::err)
                .map(|error| inline_note(error, Tone::Red, p))
        }))
}

pub(super) fn received_link(link: &str) -> String {
    crate::normalize_link(link)
}

pub(super) fn camera_button(
    error: Signal<String>,
    p: UiPalette,
) -> Option<nsh_base::ButtonElement> {
    #[cfg(target_os = "android")]
    return Some(action_button(
        "用相机扫描",
        ButtonVariant::Secondary,
        true,
        move || crate::android::scan(error),
        p,
    ));
    #[cfg(not(target_os = "android"))]
    {
        let _ = (error, p);
        None
    }
}

pub(super) fn load_qr_button(
    draft: Signal<String>,
    error: Signal<String>,
    decode: fn(usize, usize, &[u8]) -> Option<String>,
    prefix: &'static str,
    p: UiPalette,
) -> AnyElement {
    let busy = signal(false);
    action_button(
        "从二维码图片读取",
        ButtonVariant::Secondary,
        true,
        move || {
            if busy.get_untracked() {
                return;
            }
            busy.set(true);
            let before = draft.get_untracked();
            spawn(async move {
                let dialog = OpenDialog::files()
                    .filter(FileFilter::new("二维码图片", ["png", "jpg", "jpeg"]));
                let picked = pick_paths(dialog).await;
                let path = match picked {
                    Ok(Some(paths)) => paths.into_iter().next(),
                    Ok(None) => None,
                    Err(_) => {
                        busy.set(false);
                        error.set("无法打开图片选择窗口。".into());
                        return;
                    }
                };
                let Some(path) = path else {
                    busy.set(false);
                    return;
                };
                let read = move || {
                    let image = ::image::open(path).ok()?;
                    let scan = |gray: ::image::GrayImage| {
                        decode(gray.width() as usize, gray.height() as usize, gray.as_raw())
                            .map(|value| received_link(&value))
                            .filter(|link| link.starts_with(prefix))
                    };
                    if image.width().max(image.height()) > 1600
                        && let Some(link) = scan(image.thumbnail(1600, 1600).into_luma8())
                    {
                        return Some(link);
                    }
                    scan(image.into_luma8())
                };
                #[cfg(not(target_arch = "wasm32"))]
                let decoded = {
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    let result =
                        std::thread::Builder::new()
                            .name("miocube-qr".into())
                            .spawn(move || {
                                let _ = tx.send(read());
                            });
                    if result.is_err() {
                        busy.set(false);
                        error.set("无法启动二维码识别。".into());
                        return;
                    }
                    rx.await.ok().flatten()
                };
                #[cfg(target_arch = "wasm32")]
                let decoded = read();
                busy.set(false);
                // The NSH task is cancelled with its owner. Also respect
                // a newer paste or scan in a still-mounted draft.
                if draft.try_get().as_ref() != Some(&before) {
                    return;
                }
                match decoded {
                    Some(link) if link.starts_with(prefix) => {
                        error.set(String::new());
                        draft.set(link);
                    }
                    _ => error.set("图片中没有找到此操作所需的 MioCube 二维码。".into()),
                }
            });
        },
        p,
    )
    .into_element()
}

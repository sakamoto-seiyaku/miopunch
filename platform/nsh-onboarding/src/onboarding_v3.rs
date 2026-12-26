//! Setup gallery and lifecycle screens (v4). Stage comes from the running host.

use std::rc::Rc;

use miocube_types::host_ipc::{LocalApiAccessTier, LocalApiSecret};
use nsh_base::{button, input};
use nsh_core::{
    Color,
    element::{self, ImageSrc, clipboard_string, dynamic, pick_paths, set_clipboard, when},
    file_dialog::{FileFilter, OpenDialog},
    prelude::*,
};
#[cfg(not(target_os = "android"))]
use nsh_core::{element::pick_save_path, file_dialog::SaveDialog};

use crate::{
    Ui, is_guest_link,
    node::{Action, RemovedReason, RuntimeMode, Snapshot, Stage},
    recovery_v3::{Dispatch, button_row, gallery_icon},
    ui_icons::{UiIcon, icon_view},
    ui_kit::{
        ButtonVariant, ProgressTone, Tone, UiPalette, action_button, action_button_sm,
        action_button_xs, apple_group_card, copy_local_only_secret, grouped_node_id, inline_note,
        password_strength_score, progress_bar, short_node_id, status_dot, surface_box,
    },
};

/// Optional reuse of the shell's real QR encoder and decoder.
#[derive(Clone, Copy, Default)]
pub struct QrCallbacks {
    pub image: Option<fn(&str) -> Option<ImageSrc>>,
    pub decode: Option<fn(usize, usize, &[u8]) -> Option<String>>,
}

const GUEST_ACCESS_GUIDANCE: &str = "此工作台无法打开访客服务。请在支持访客访问的客户端中打开链接，或通过独立节点的 LocalAPI 兑换。";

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
    let join_open = signal(ui.delivered_join_link.with_untracked(Option::is_some));
    let invite_draft = signal(String::new());

    effect(move || {
        if let Some(link) = ui.delivered_join_link.get() {
            element::batch(|| {
                ui.delivered_join_link.set(None);
                invite_draft.set(link);
                join_open.set(true);
            });
        }
    });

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
                        view()
                            .w_full()
                            .max_w(px(460.0))
                            .flex_col()
                            .gap(px(14.0))
                            .p(px(24.0))
                            .rounded(px(18.0))
                            .bg(p.bg_card)
                            .text_color(p.text_1)
                            .border_1()
                            .border_color(p.border)
                            .shadow([BoxShadow {
                                offset_y: px(12.0),
                                blur: px(36.0),
                                color: Color::rgba(15, 23, 42, 20),
                                ..BoxShadow::default()
                            }])
                            .child(dynamic(move || {
                                let (stage, reconnecting, member) = stage.get();
                                let send = dispatch.clone();
                                if reconnecting {
                                    return reconnect_card(send, p);
                                }
                                match stage {
                                    Stage::New => {
                                        if join_open.get() {
                                            join_screen(
                                                state,
                                                false,
                                                alias,
                                                invite_draft,
                                                join_open,
                                                send,
                                                qr,
                                                p,
                                            )
                                        } else {
                                            welcome_screen(state, alias, join_open, send, p)
                                        }
                                    }
                                    Stage::Pairing => join_screen(
                                        state,
                                        true,
                                        alias,
                                        invite_draft,
                                        join_open,
                                        send,
                                        qr,
                                        p,
                                    ),
                                    Stage::Recovery => recovery_required_screen(state, send, p),
                                    Stage::RestoringAuthorization => gallery_header(
                                        UiIcon::Shield,
                                        "正在核对换机授权",
                                        Some("请让网络中的另一台成员设备保持在线。核对完成前，暂时无法使用服务或审批加入申请。"),
                                        p,
                                    )
                                    .into_element(),
                                    Stage::Contacting | Stage::AwaitingApproval | Stage::Saving => {
                                        joining_screen(state, stage, join_open, send, p)
                                    }
                                    Stage::Ready if member => joined_screen(enter.clone(), p),
                                    Stage::Ready => gallery_header(
                                        UiIcon::Lock,
                                        "成员工作台不可用",
                                        Some(GUEST_ACCESS_GUIDANCE),
                                        p,
                                    )
                                    .into_element(),
                                    other => exceptional_screen(ui, other, join_open, send, p),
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

// ---------------------------------------------------------------------------
// 3.1 Welcome: minimal title + clickable local-name pill + 2 action cards
// ---------------------------------------------------------------------------

fn welcome_screen(
    state: Signal<Snapshot>,
    alias: Signal<String>,
    join_open: Signal<bool>,
    send: Dispatch,
    p: UiPalette,
) -> AnyElement {
    let editing_name = signal(false);
    let shown_name = computed(move || {
        let draft = alias.get();
        let trimmed = draft.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
        state.with(|s| {
            s.display_name
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| "系统默认名称".to_owned())
        })
    });

    let send_join = send.clone();
    let send_create = send;

    view()
        .flex_col()
        .gap(px(16.0))
        // Hero header
        .child(
            view()
                .flex_col()
                .items_center()
                .gap(px(8.0))
                .child(gallery_icon(UiIcon::Network, p))
                .child(
                    text("你的设备，从此浑然一体")
                        .text_size(px(20.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_1),
                )
                .child(
                    text("将你的电脑与手机连成私密空间，点对点传输文件、跨屏控制与共享桌面。")
                        .text_size(px(12.5))
                        .text_color(p.text_2),
                ),
        )
        // Clickable local-name capsule (collapsed by default, expands inline on press)
        .child(
            view()
                .flex_col()
                .items_center()
                .gap(px(8.0))
                .child(
                    button()
                        .accessibility_label(Some(SharedString::from("编辑本机名称")))
                        .px(px(12.0))
                        .py(px(5.0))
                        .rounded_full()
                        .bg(p.bg_subtle)
                        .border_1()
                        .border_color(p.border)
                        .hover(|s| s.bg(p.bg_hover))
                        .on_press(move || editing_name.set(!editing_name.get_untracked()))
                        .child(
                            text(move || format!("本机名称：{} ✎", shown_name.get()))
                                .text_size(px(12.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_2),
                        ),
                )
                .child(when(
                    move || editing_name.get(),
                    move || {
                        view()
                            .w_full()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                style_input(input(), p)
                                    .flex_1()
                                    .label("本机名称")
                                    .placeholder("留空则使用系统设备名")
                                    .value(move || alias.get())
                                    .on_change(move |v: &str| alias.set(v.to_owned())),
                            )
                            .child(action_button_sm("完成", ButtonVariant::Secondary, p, move || {
                                editing_name.set(false);
                            }))
                    },
                )),
        )
        // Two independent entry cards
        .child(
            view()
                .flex_col()
                .gap(px(10.0))
                .child(welcome_choice_card(
                    UiIcon::Qr,
                    "加入已有网络",
                    "出示配对二维码，或粘贴已有设备的邀请链接 / 入网码",
                    true,
                    move || {
                        let name = alias.get_untracked().trim().to_owned();
                        join_open.set(true);
                        send_join(Action::Pair(name));
                    },
                    p,
                ))
                .child(welcome_choice_card(
                    UiIcon::Shield,
                    "创建我的网络",
                    "从这台设备起步，建立由你掌控的私有网络",
                    false,
                    move || {
                        let name = alias.get_untracked().trim().to_owned();
                        send_create(Action::Create(name));
                    },
                    p,
                )),
        )
        .into_element()
}

fn welcome_choice_card(
    icon: UiIcon,
    title: &'static str,
    subtitle: &'static str,
    primary: bool,
    on_press: impl Fn() + 'static,
    p: UiPalette,
) -> AnyElement {
    button()
        .accessibility_label(Some(SharedString::from(title)))
        .w_full()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .p(px(14.0))
        .rounded(px(14.0))
        .border_1()
        .border_color(if primary { p.accent_border } else { p.border })
        .bg(if primary { p.accent_soft } else { p.bg_canvas })
        .hover(|s| s.bg(p.bg_hover))
        .on_press(on_press)
        .child(
            view()
                .flex_row()
                .flex_1()
                .min_w(px(0.0))
                .items_center()
                .gap(px(12.0))
                .child(
                    view()
                        .size(px(36.0))
                        .flex_shrink_0()
                        .rounded(px(10.0))
                        .bg(p.bg_card)
                        .border_1()
                        .border_color(p.border)
                        .items_center()
                        .justify_center()
                        .child(icon_view(
                            icon,
                            18.0,
                            if primary { p.accent } else { p.text_2 },
                        )),
                )
                .child(
                    view()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.0))
                        .gap(px(2.0))
                        .child(
                            text(title)
                                .text_size(px(14.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_1),
                        )
                        .child(
                            text(subtitle)
                                .text_size(px(12.0))
                                .text_color(p.text_2),
                        ),
                ),
        )
        .child(text("›").text_size(px(18.0)).text_color(p.text_3))
        .into_element()
}

// ---------------------------------------------------------------------------
// 3.2 Join: single screen (QR pairing code on top + "或" + smart input below)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn join_screen(
    state: Signal<Snapshot>,
    is_pairing_stage: bool,
    alias: Signal<String>,
    invite: Signal<String>,
    join_open: Signal<bool>,
    send: Dispatch,
    qr: QrCallbacks,
    p: UiPalette,
) -> AnyElement {
    let error = signal(String::new());
    let copied = signal(None::<Result<(), &'static str>>);

    effect(move || {
        invite.with(|_| ());
        error.set(String::new());
    });

    let pairing_code = computed(move || {
        state.with(|s| {
            if s.service_access_tier
                .is_some_and(|tier| tier != LocalApiAccessTier::Admin)
            {
                None
            } else {
                Some(s.code.clone())
            }
        })
    });

    let guest_guidance = computed(move || invite.with(|draft| is_guest_link(draft)));

    let send_back = send.clone();
    let send_retry_pair = send.clone();
    let send_join = send;

    view()
        .flex_col()
        .gap(px(14.0))
        // Header: ‹ 返回 + 加入已有网络
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(
                    button()
                        .accessibility_label(Some(SharedString::from("返回")))
                        .px(px(8.0))
                        .py(px(4.0))
                        .rounded(px(8.0))
                        .bg(Color::TRANSPARENT)
                        .hover(|s| s.bg(p.bg_hover))
                        .on_press(move || {
                            join_open.set(false);
                            if is_pairing_stage {
                                send_back(Action::CancelPair);
                            }
                        })
                        .child(
                            text("‹ 返回")
                                .text_size(px(13.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.accent),
                        ),
                )
                .child(
                    text("加入已有网络")
                        .text_size(px(16.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_1),
                ),
        )
        // Upper section: Direct pairing QR code + Copy pairing link
        .child(
            apple_group_card(p)
                .bg(p.bg_canvas)
                .child(
                    view()
                        .flex_col()
                        .items_center()
                        .gap(px(10.0))
                        .p(px(16.0))
                        .child(
                            text("让已有管理员设备扫描此配对二维码")
                                .text_size(px(12.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_1),
                        )
                        .child(dynamic(move || {
                            let send_retry_pair = send_retry_pair.clone();
                            match pairing_code.get() {
                                None => inline_note("配对二维码仅本机管理员可查看。", Tone::Blue, p)
                                    .into_element(),
                                Some(code) if code.is_empty() => view()
                                    .flex_col()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(
                                        text("正在准备本机配对二维码…")
                                            .text_size(px(12.0))
                                            .text_color(p.text_2),
                                    )
                                    .child(action_button_xs(
                                        "生成配对二维码",
                                        ButtonVariant::Secondary,
                                        p,
                                        move || {
                                            send_retry_pair(Action::Pair(
                                                alias.get_untracked().trim().to_owned(),
                                            ));
                                        },
                                    ))
                                    .into_element(),
                                Some(code) => {
                                    let rendered = qr.image.and_then(|render| render(&code));
                                    let shareable = LocalApiSecret::from(code);
                                    view()
                                        .flex_col()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(rendered.map(|src| {
                                            view()
                                                .p(px(8.0))
                                                .rounded(px(12.0))
                                                // Keep white quiet-zone for QR scannability in dark mode.
                                                .bg(Color::rgba(255, 255, 255, 255))
                                                .border_1()
                                                .border_color(p.border)
                                                .child(
                                                    image(src)
                                                        .w(px(168.0))
                                                        .aspect_ratio(1.0)
                                                        .label("本机配对二维码"),
                                                )
                                        }))
                                        .child(dynamic(move || {
                                            let shareable = shareable.clone();
                                            action_button_xs(
                                                if copied.get() == Some(Ok(())) {
                                                    "已复制配对链接"
                                                } else {
                                                    "复制配对链接"
                                                },
                                                ButtonVariant::Secondary,
                                                p,
                                                move || {
                                                    copied.set(Some(copy_local_only_secret(
                                                        shareable.as_str(),
                                                    )));
                                                },
                                            )
                                        }))
                                        .child(dynamic(move || {
                                            copied
                                                .get()
                                                .and_then(Result::err)
                                                .map(|err| inline_note(err, Tone::Red, p))
                                        }))
                                        .into_element()
                                }
                            }
                        })),
                ),
        )
        // Divider: "或"
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .child(view().flex_1().h(px(1.0)).bg(p.border))
                .child(text("或").text_size(px(12.0)).text_color(p.text_3))
                .child(view().flex_1().h(px(1.0)).bg(p.border)),
        )
        // Lower section: Smart single-line input + Paste + Read QR / Camera + Join
        .child(
            view()
                .flex_col()
                .gap(px(10.0))
                .child(
                    style_input(input(), p)
                        .label("邀请链接或入网码")
                        .placeholder("粘贴邀请链接或免审批入网码")
                        .value(move || invite.get())
                        .on_change(move |v: &str| invite.set(v.to_owned())),
                )
                .child(
                    button_row()
                        .child(action_button_sm(
                            "粘贴",
                            ButtonVariant::Secondary,
                            p,
                            move || {
                                spawn(async move {
                                    let value = clipboard_string().await;
                                    let link = received_link(&value);
                                    let _ = invite.try_set(link);
                                });
                            },
                        ))
                        .child(qr.decode.map(|decode| {
                            load_qr_button(invite, error, decode, "miocube://", p)
                        }))
                        .child(camera_button(error, p)),
                )
                .child(when(guest_guidance, move || {
                    inline_note(GUEST_ACCESS_GUIDANCE, Tone::Blue, p)
                }))
                .child(dynamic(move || {
                    let msg = error.get();
                    (!msg.is_empty()).then(|| inline_note(msg, Tone::Red, p))
                }))
                .child(when(
                    move || !guest_guidance.get(),
                    move || {
                        let send_join = send_join.clone();
                        dynamic(move || {
                            let ready = !invite.with(|v| v.trim().is_empty());
                            let send_join = send_join.clone();
                            action_button(
                                "加入",
                                ButtonVariant::Primary,
                                ready,
                                move || {
                                    let code = received_link(&invite.get_untracked());
                                    if code.is_empty() {
                                        return;
                                    }
                                    if is_guest_link(&code) {
                                        return;
                                    }
                                    let precode = has_precode(&code);
                                    let device_alias = alias.get_untracked().trim().to_owned();
                                    invite.set(String::new());
                                    if is_pairing_stage {
                                        send_join(Action::CancelPair);
                                    }
                                    send_join(Action::Join {
                                        invitation: code.into(),
                                        alias: device_alias,
                                        precode,
                                    });
                                },
                                p,
                            )
                            .w_full()
                        })
                    },
                )),
        )
        .into_element()
}

// ---------------------------------------------------------------------------
// 3.3 Joining / AwaitingApproval / Saving / Joined (clean, no steps/ID/rename)
// ---------------------------------------------------------------------------

fn joining_screen(
    state: Signal<Snapshot>,
    stage: Stage,
    join_open: Signal<bool>,
    send: Dispatch,
    p: UiPalette,
) -> AnyElement {
    let device_label = computed(move || {
        state.with(|s| {
            s.display_name
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| "本机".to_owned())
        })
    });

    match stage {
        Stage::Contacting => gallery_header(
            UiIcon::Link,
            "正在联系邀请设备…",
            Some("请保持联网。申请送达后将自动进入等待管理员批准。"),
            p,
        )
        .child(
            action_button(
                "取消申请",
                ButtonVariant::Secondary,
                true,
                move || {
                    join_open.set(false);
                    send(Action::CancelJoin);
                },
                p,
            )
            .w_full(),
        )
        .into_element(),
        Stage::AwaitingApproval => gallery_header(
            UiIcon::Shield,
            "等待管理员批准",
            Some("入网申请已送达，请在管理员设备的「添加设备」中点击批准。"),
            p,
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .px(px(12.0))
                .py(px(8.0))
                .rounded(px(10.0))
                .bg(p.bg_canvas)
                .border_1()
                .border_color(p.border)
                .child(status_dot(Some(Tone::Blue), p))
                .child(
                    text(move || format!("申请设备：{}", device_label.get()))
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_1),
                ),
        )
        .child(
            action_button(
                "取消申请",
                ButtonVariant::Secondary,
                true,
                move || {
                    join_open.set(false);
                    send(Action::CancelJoin);
                },
                p,
            )
            .w_full(),
        )
        .into_element(),
        Stage::Saving => gallery_header(
            UiIcon::Lock,
            "正在完成加入…",
            Some("正在验证并保存本机入网资料，完成后即可开始使用。"),
            p,
        )
        .into_element(),
        _ => unreachable!("only joining stages enter joining_screen"),
    }
}

fn joined_screen(on_enter: Rc<dyn Fn()>, p: UiPalette) -> AnyElement {
    view()
        .flex_col()
        .items_center()
        .gap(px(14.0))
        .child(
            view()
                .size(px(48.0))
                .rounded(px(14.0))
                .bg(p.green_soft)
                .items_center()
                .justify_center()
                .child(icon_view(UiIcon::Check, 24.0, p.green)),
        )
        .child(
            text("这台设备已加入网络")
                .text_size(px(20.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text_1),
        )
        .child(
            text("现在你可以直接传输文件、共享剪贴板、跨屏控制或查看桌面。")
                .text_size(px(13.0))
                .text_color(p.text_2),
        )
        .child(
            action_button("开始使用", ButtonVariant::Primary, true, move || on_enter(), p)
                .w_full(),
        )
        .into_element()
}

// ---------------------------------------------------------------------------
// 3.4 First-time Recovery Card Save (collapses form on success -> single CTA)
// ---------------------------------------------------------------------------

fn recovery_required_screen(state: Signal<Snapshot>, send: Dispatch, p: UiPalette) -> AnyElement {
    let passphrase = signal_with(LocalApiSecret::default(), SignalEquals::Never);
    let confirm = signal_with(LocalApiSecret::default(), SignalEquals::Never);
    let saving = signal(false);
    let save_result = signal(None::<Result<(), String>>);
    let owner = Owner::current();

    let exported = computed(move || {
        if save_result.with(|r| matches!(r, Some(Ok(())))) {
            return true;
        }
        #[cfg(target_os = "android")]
        {
            state.with(|s| s.recovery_exported)
        }
        #[cfg(not(target_os = "android"))]
        {
            let _ = state;
            false
        }
    });

    let send_export = send.clone();
    let on_save = move || {
        saving.set(true);
        save_result.set(None);
        let mut secret = LocalApiSecret::default();
        passphrase.update(|src| std::mem::swap(&mut secret, src));
        confirm.set(LocalApiSecret::default());
        let send = send_export.clone();
        let (done, prepared) = tokio::sync::oneshot::channel();
        send(Action::PrepareRecoveryFile {
            passphrase: secret,
            receipt: done,
        });
        owner.run(|| {
            spawn(async move {
                let outcome = async {
                    let file = prepared.await.map_err(|_| "未收到恢复卡生成结果。")??;
                    #[cfg(target_os = "android")]
                    {
                        crate::android::save_recovery_card(file).await
                    }
                    #[cfg(not(target_os = "android"))]
                    {
                        let dialog = SaveDialog::new()
                            .title("保存加密离线恢复卡")
                            .file_name("MioCube-恢复卡.txt");
                        let destination = pick_save_path(dialog)
                            .await
                            .map_err(|_| "无法打开保存窗口。")?
                            .ok_or("恢复卡尚未保存。")?;
                        let (done, saved) = tokio::sync::oneshot::channel();
                        send(Action::SaveRecoveryFile {
                            file,
                            destination,
                            receipt: done,
                        });
                        saved.await.map_err(|_| "未收到恢复卡写入结果。")?
                    }
                }
                .await;
                let _ = save_result.try_set(Some(outcome));
                let _ = saving.try_set(false);
            });
        });
    };

    let strength = computed(move || {
        passphrase
            .with(|value| (!value.is_empty()).then(|| password_strength_score(value.as_str())))
    });
    let mismatch = computed(move || {
        confirm.with(|again| {
            !again.is_empty() && passphrase.with(|value| value.as_str() != again.as_str())
        })
    });
    let send_enter = send.clone();
    let send_skip = send;

    gallery_header(
        UiIcon::Key,
        "保存离线恢复卡",
        Some("离线恢复卡可用于找回原网络的管理权。请设置口令加密后保存在与本机分开的位置。"),
        p,
    )
    .child(dynamic(move || {
        if exported.get() {
            let send_enter = send_enter.clone();
            return view()
                .flex_col()
                .gap(px(12.0))
                .child(inline_note("✓ 已保存加密离线恢复卡", Tone::Green, p))
                .child(
                    action_button(
                        "进入我的设备",
                        ButtonVariant::Primary,
                        true,
                        move || {
                            passphrase.set(LocalApiSecret::default());
                            confirm.set(LocalApiSecret::default());
                            send_enter(Action::RecoverySaved);
                        },
                        p,
                    )
                    .w_full(),
                )
                .into_element();
        }

        let on_save = on_save.clone();
        let send_skip = send_skip.clone();
        view()
            .flex_col()
            .gap(px(10.0))
            .child(
                view()
                    .flex_col()
                    .gap(px(5.0))
                    .child(
                        text("设置恢复卡加密口令（至少 8 位）")
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_2),
                    )
                    .child(
                        style_input(input(), p)
                            .label("设置恢复卡加密口令（至少 8 位）")
                            .masked(true)
                            .value(move || passphrase.with(|v| v.as_str().to_owned()))
                            .on_change(move |v: &str| passphrase.set(v.to_owned().into())),
                    ),
            )
            .child(dynamic(move || {
                strength.get().map(|(score, tone)| {
                    let (label, fill) = match tone {
                        Tone::Green => ("强", ProgressTone::Done),
                        Tone::Amber => ("中", ProgressTone::Paused),
                        _ => ("弱", ProgressTone::Interrupted),
                    };
                    view()
                        .flex_col()
                        .gap(px(4.0))
                        .child(
                            text(format!("口令强度：{label}"))
                                .text_size(px(11.5))
                                .text_color(p.text_2),
                        )
                        .child(progress_bar(f32::from(score) / 100.0, fill, p))
                })
            }))
            .child(
                view()
                    .flex_col()
                    .gap(px(5.0))
                    .child(
                        text("再次输入口令")
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_2),
                    )
                    .child(
                        style_input(input(), p)
                            .label("再次输入口令")
                            .masked(true)
                            .value(move || confirm.with(|v| v.as_str().to_owned()))
                            .on_change(move |v: &str| confirm.set(v.to_owned().into())),
                    ),
            )
            .child(when(
                move || mismatch.get(),
                move || inline_note("两次输入的口令不一致。", Tone::Amber, p),
            ))
            .child(dynamic(move || {
                save_result.with(|res| match res {
                    Some(Err(err)) => Some(inline_note(
                        crate::sanitize_diagnostic_text(err),
                        Tone::Red,
                        p,
                    )),
                    _ => None,
                })
            }))
            .child(dynamic(move || {
                let busy = saving.get();
                let matches = passphrase.with(|v| {
                    v.encode_utf16().count() >= 8 && confirm.with(|c| v.as_str() == c.as_str())
                });
                let on_save = on_save.clone();
                action_button(
                    if busy {
                        "正在保存加密恢复卡…"
                    } else {
                        "保存加密恢复卡"
                    },
                    ButtonVariant::Primary,
                    matches && !busy,
                    move || on_save(),
                    p,
                )
                .w_full()
            }))
            .child((!cfg!(target_os = "android")).then(|| {
                action_button_sm(
                    "已通过其他方式保存，直接进入",
                    ButtonVariant::Ghost,
                    p,
                    move || {
                        passphrase.set(LocalApiSecret::default());
                        confirm.set(LocalApiSecret::default());
                        send_skip(Action::RecoverySaved);
                    },
                )
            }))
            .into_element()
    }))
    .into_element()
}

// ---------------------------------------------------------------------------
// 3.5 Exceptional & Removed screens (minimal, no local_identity / verification)
// ---------------------------------------------------------------------------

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

fn exceptional_screen(
    ui: Ui,
    stage: Stage,
    join_open: Signal<bool>,
    send: Dispatch,
    p: UiPalette,
) -> AnyElement {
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
            Some("请检查下方的状态信息，排除问题后重新打开 MioCube。"),
            p,
        )
        .into_element(),
        Stage::Down => {
            let paused = computed(move || state.with(|s| s.network_paused));
            dynamic(move || {
                let send = send.clone();
                gallery_header(
                    UiIcon::Pause,
                    if paused.get() {
                        "同步已暂停"
                    } else {
                        "MioCube 节点已停止"
                    },
                    Some("本机文件、身份和配置保持原样。"),
                    p,
                )
                .child(
                    action_button(
                        if paused.get() {
                            "恢复同步"
                        } else {
                            "重新上线"
                        },
                        ButtonVariant::Primary,
                        true,
                        move || send(Action::ResumeNetwork),
                        p,
                    )
                    .w_full(),
                )
            })
        }
        Stage::Rejected => dynamic(move || {
            let attached = state.with(|s| s.runtime_mode.is_service_attached());
            let can_retry = !attached
                || state.with(|s| s.service_access_tier == Some(LocalApiAccessTier::Admin));
            let daemon = attached && cfg!(all(target_os = "linux", feature = "linux-gui"));
            let detail = if !can_retry {
                "管理员已拒绝本次申请。请由本机管理员重新申请。"
            } else if daemon {
                "管理员已拒绝本次申请。请在同一守护进程上运行 miocube reapply 重新申请。"
            } else {
                "管理员未批准本次加入申请。你可以返回重试，发起新的加入请求。"
            };
            let send = send.clone();
            gallery_header(UiIcon::Warning, "加入申请未被批准", None, p)
                .child(inline_note(detail, Tone::Red, p))
                .child((can_retry && !daemon).then(|| {
                    action_button(
                        "返回重试",
                        ButtonVariant::Primary,
                        true,
                        move || send(Action::Retry),
                        p,
                    )
                    .w_full()
                }))
        }),
        Stage::Removed => {
            let reason = computed(move || state.with(|s| s.removed_reason));
            dynamic(move || {
                let send_retry = send.clone();
                let send_reset = send.clone();
                match reason.get() {
                    RemovedReason::SelfLeft => view()
                        .flex_col()
                        .items_center()
                        .gap(px(14.0))
                        .child(gallery_icon(UiIcon::Shield, p))
                        .child(
                            text("你已主动退出当前网络")
                                .text_size(px(20.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_1),
                        )
                        .child(
                            text("本机入网凭据已清理，本地已接收文件不受影响。")
                                .text_size(px(13.0))
                                .text_color(p.text_2),
                        )
                        .child(
                            action_button(
                                "加入其他网络 / 创建新网络",
                                ButtonVariant::Primary,
                                true,
                                move || {
                                    join_open.set(false);
                                    send_reset(Action::CancelJoin);
                                },
                                p,
                            )
                            .w_full(),
                        )
                        .child(
                            action_button(
                                "重新接入",
                                ButtonVariant::Secondary,
                                true,
                                move || send_retry(Action::Retry),
                                p,
                            )
                            .w_full(),
                        )
                        .into_element(),
                    RemovedReason::Kicked => view()
                        .flex_col()
                        .items_center()
                        .gap(px(14.0))
                        .child(gallery_icon(UiIcon::Warning, p))
                        .child(
                            text("本机已被管理员移出网络")
                                .text_size(px(20.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_1),
                        )
                        .child(
                            text("你已无法连接原网络中的设备；如需恢复请联系管理员重新审批，或加入其他网络。")
                                .text_size(px(13.0))
                                .text_color(p.text_2),
                        )
                        .child(
                            action_button(
                                "重新申请加入原网络",
                                ButtonVariant::Primary,
                                true,
                                move || send_retry(Action::Retry),
                                p,
                            )
                            .w_full(),
                        )
                        .child(
                            action_button(
                                "加入其他网络 / 创建新网络",
                                ButtonVariant::Secondary,
                                true,
                                move || {
                                    join_open.set(false);
                                    send_reset(Action::CancelJoin);
                                },
                                p,
                            )
                            .w_full(),
                        )
                        .into_element(),
                    RemovedReason::Unknown => view()
                        .flex_col()
                        .items_center()
                        .gap(px(14.0))
                        .child(gallery_icon(UiIcon::Shield, p))
                        .child(
                            text("本机已离开或被移出网络")
                                .text_size(px(20.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_1),
                        )
                        .child(
                            text("本机已不再具有原网络的成员资格，本地已保存的文件不受影响。")
                                .text_size(px(13.0))
                                .text_color(p.text_2),
                        )
                        .child(
                            action_button(
                                "重新申请加入原网络",
                                ButtonVariant::Primary,
                                true,
                                move || send_retry(Action::Retry),
                                p,
                            )
                            .w_full(),
                        )
                        .child(
                            action_button(
                                "加入其他网络 / 创建新网络",
                                ButtonVariant::Secondary,
                                true,
                                move || {
                                    join_open.set(false);
                                    send_reset(Action::CancelJoin);
                                },
                                p,
                            )
                            .w_full(),
                        )
                        .into_element(),
                }
            })
        }
        Stage::GuestEnded => gallery_header(
            UiIcon::Lock,
            "访客访问已结束",
            Some("本次链接的访问权限已终止。如需再次访问，请联系分享者。"),
            p,
        )
        .into_element(),
        _ => unreachable!("other stages have their own screen"),
    }
}

fn gallery_header(
    icon: UiIcon,
    title: &'static str,
    detail: Option<&'static str>,
    p: UiPalette,
) -> View {
    view()
        .flex_col()
        .gap(px(10.0))
        .child(gallery_icon(icon, p))
        .child(
            text(title)
                .text_size(px(20.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text_1),
        )
        .child(detail.map(|line| text(line).text_size(px(13.0)).text_color(p.text_2)))
}

fn style_input(input: nsh_base::Input, p: UiPalette) -> nsh_base::Input {
    input
        .w_full()
        .h(px(36.0))
        .px(px(10.0))
        .rounded(px(8.0))
        .border_1()
        .border_color(p.border_strong)
        .bg(p.bg_card)
        .text_color(p.text_1)
        .focus(|s| s.border_color(p.accent))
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

// ---------------------------------------------------------------------------
// Shared `pub(super)` helpers preserved for `network_v3` and `shell_overlays_v4`
// ---------------------------------------------------------------------------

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
    let shareable = LocalApiSecret::from(code.to_owned());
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

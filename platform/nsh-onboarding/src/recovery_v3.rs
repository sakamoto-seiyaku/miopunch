//! Recovery and backup views. Verification never authorizes or restores a node.

use std::{path::PathBuf, rc::Rc};

use miocube_types::{device::DeviceAction, host_ipc::LocalApiSecret};
use nsh_base::input;
use nsh_core::{
    element::{dynamic, pick_paths, pick_save_path, when},
    file_dialog::{FileFilter, OpenDialog, SaveDialog},
    prelude::*,
};

use crate::{
    node::{Action, BackupExportState, RecoveryCardSource, Snapshot, VerifyRecoveryOutcome},
    ui_icons::{UiIcon, icon_view},
    ui_kit::{
        ButtonVariant, ProgressTone, Tone, UiPalette, action_button, badge, card, grouped_node_id,
        inline_note, modal_backdrop_card, password_strength_score, progress_bar, section_header,
    },
};

pub(super) type Dispatch = Rc<dyn Fn(Action)>;

#[derive(Clone, Copy, PartialEq)]
enum Dialog {
    Backup,
    RecoveryCard,
    Verify,
    Leave,
}

/// Mount in the network page's 安全与恢复 tab.
pub fn recovery_view(
    state: Signal<Snapshot>,
    send: impl Fn(Action) + 'static,
    p: UiPalette,
) -> AnyElement {
    let send: Dispatch = Rc::new(send);
    let dialog = signal(None::<Dialog>);
    let local = computed(move || state.with(|s| s.devices.iter().find(|d| d.own).cloned()));
    let holds_genesis = computed(move || state.with(|s| s.holds_genesis));
    let backup = computed(move || state.with(|s| s.backup_export.clone()));

    view()
        .flex_col()
        .gap(px(16.0))
        .child(
            card(p)
                .child(section_header("创世保管设备", None, p))
                .child(dynamic(move || {
                    if holds_genesis.get() {
                        view()
                            .flex_col()
                            .gap(px(6.0))
                            .child(badge("本机持有创世凭证", Tone::Blue, p))
                            .child(local.get().map(|d| {
                                text(grouped_node_id(&d.id)).font_family("Consolas, monospace")
                            }))
                    } else {
                        view().child(badge("本机不持有创世凭证", Tone::Neutral, p))
                    }
                }))
                .child(
                    text("创世凭证用于确认受保护的管理操作。当前界面只能查看本机的保管状态。")
                        .text_color(p.text_2),
                ),
        )
        .child(
            card(p)
                .child(section_header("换机加密包", None, p))
                .child(
                    text("备份本机身份和状态。换机加密包与用于找回网络管理权的恢复卡用途不同。")
                        .text_color(p.text_2),
                )
                .child(dynamic(move || backup_status(&backup.get(), p)))
                .child(dynamic(move || {
                    action_button(
                        "导出换机加密包",
                        ButtonVariant::Primary,
                        !secret_job_running(state),
                        move || dialog.set(Some(Dialog::Backup)),
                        p,
                    )
                    .self_start()
                })),
        )
        .child(
            card(p)
                .child(section_header("离线恢复卡", None, p))
                .child(
                    text("验证恢复卡只检查卡片及其网络 ID，不会恢复网络权限或替换本机。")
                        .text_color(p.text_2),
                )
                .child(verification_result(state, p))
                .child(
                    button_row()
                        .child(when(
                            move || holds_genesis.get(),
                            move || {
                                action_button(
                                    "导出恢复卡",
                                    ButtonVariant::Secondary,
                                    true,
                                    move || dialog.set(Some(Dialog::RecoveryCard)),
                                    p,
                                )
                            },
                        ))
                        .child(dynamic(move || {
                            action_button(
                                "验证恢复卡",
                                ButtonVariant::Secondary,
                                !secret_job_running(state),
                                move || dialog.set(Some(Dialog::Verify)),
                                p,
                            )
                        })),
                ),
        )
        .child(when(
            move || local.with(Option::is_some),
            move || {
                card(p)
                    .border_color(p.red_border)
                    .child(section_header("退出私有网", None, p))
                    .child(
                        text("退出将结束本机的成员资格和连接，已保存的文件不受影响。")
                            .text_color(p.text_2),
                    )
                    .child(dynamic(move || {
                        let allowed = local.with(|d| {
                            d.as_ref()
                                .is_some_and(|d| !d.administrator || holds_genesis.get())
                        });
                        view()
                            .flex_col()
                            .gap(px(8.0))
                            .child((!allowed).then(|| {
                                inline_note(
                                    "管理员退出需要创世确认。本机没有可用于签名的创世凭证。",
                                    Tone::Amber,
                                    p,
                                )
                            }))
                            .child(
                                action_button(
                                    "退出私有网",
                                    ButtonVariant::Danger,
                                    allowed,
                                    move || dialog.set(Some(Dialog::Leave)),
                                    p,
                                )
                                .self_start(),
                            )
                    }))
            },
        ))
        .child(dynamic(move || {
            let open = dialog.get()?;
            let close = move || dialog.set(None);
            let dispatch = send.clone();
            Some(match open {
                Dialog::Backup => modal_backdrop_card("导出换机加密包", close, p)
                    .child(backup_form(state, dispatch, close, p))
                    .into_element(),
                Dialog::RecoveryCard => modal_backdrop_card("导出离线恢复卡", close, p)
                    .child(recovery_save_view(
                        state,
                        move |action| dispatch(action),
                        false,
                        p,
                    ))
                    .into_element(),
                Dialog::Verify => modal_backdrop_card("验证离线恢复卡", close, p)
                    .child(verification_form(state, dispatch, close, p))
                    .into_element(),
                Dialog::Leave => modal_backdrop_card("确认退出私有网", close, p)
                    .child(leave_confirmation(state, dispatch, close, p))
                    .into_element(),
            })
        }))
        .into_element()
}

/// Export to a user-selected file using the host's real write receipt. On
/// first setup, acknowledgment is an independent action checked by the host;
/// this also supports an export already recorded before this view was opened.
pub fn recovery_save_view(
    state: Signal<Snapshot>,
    send: impl Fn(Action) + 'static,
    require_ack: bool,
    p: UiPalette,
) -> AnyElement {
    let send: Dispatch = Rc::new(send);
    let passphrase = secret_signal();
    let confirm = secret_signal();
    let choosing_or_saving = signal(false);
    let result = signal(None::<Result<(), String>>);
    // The form, not the reactive export button, owns the picker and its
    // write receipt. The host removes the file if the form abandons its receipt.
    let owner = Owner::current();
    let send_export = send.clone();
    let choose = move || {
        choosing_or_saving.set(true);
        result.set(None);
        let send = send_export.clone();
        owner.run(|| {
            spawn(async move {
                #[cfg(not(target_os = "android"))]
                let path = {
                    let dialog = SaveDialog::new()
                        .title("保存恢复卡")
                        .file_name("MioCube-恢复卡.txt");
                    match pick_save_path(dialog).await {
                        Ok(Some(path)) => path,
                        Ok(None) => {
                            let _ = choosing_or_saving.try_set(false);
                            return;
                        }
                        Err(_) => {
                            let _ = result.try_set(Some(Err("无法打开保存窗口。".into())));
                            let _ = choosing_or_saving.try_set(false);
                            return;
                        }
                    }
                };
                let Some(passphrase) = take_secret_if_open(passphrase) else {
                    return;
                };
                confirm.set(String::new().into());
                #[cfg(target_os = "android")]
                let receipt = crate::android::save_recovery_card(send, passphrase).await;
                #[cfg(not(target_os = "android"))]
                let receipt = {
                    let (done, saved) = tokio::sync::oneshot::channel();
                    send(Action::ExportRecovery {
                        path,
                        passphrase,
                        receipt: Some(done),
                    });
                    saved
                        .await
                        .unwrap_or_else(|_| Err("未收到恢复卡写入结果。".into()))
                };
                let _ = result.try_set(Some(receipt));
                let _ = choosing_or_saving.try_set(false);
            })
        });
    };
    view()
        .flex_col()
        .gap(px(12.0))
        .child(
            text("恢复卡可用于找回原私有网的管理权。请把卡片保存在与本机分开的位置。")
                .text_color(p.text_2),
        )
        .child((!cfg!(target_os = "android")).then(|| {
            text(
            "本界面可导出加密文件。若已通过其他受支持的方式保存恢复卡，可直接确认；无需再设置口令。"
        ).text_color(p.text_2)
        }))
        .child(password_pair(passphrase, confirm, p))
        .child(dynamic(move || {
            let busy = choosing_or_saving.get();
            let ready = secret_pair_matches(passphrase, confirm) && !secret_job_running(state);
            let choose = choose.clone();
            action_button(
                if busy {
                    "正在保存恢复卡…"
                } else {
                    "导出加密恢复卡"
                },
                ButtonVariant::Primary,
                ready && !busy,
                choose,
                p,
            )
            .self_start()
        }))
        .child(dynamic(move || {
            result.get().map(|result| match result {
                Ok(()) => inline_note("恢复卡文件已写入所选位置。", Tone::Green, p),
                Err(error) => inline_note(crate::sanitize_diagnostic_text(&error), Tone::Red, p),
            })
        }))
        .child(require_ack.then(|| {
            dynamic(move || {
                let send = send.clone();
                let saved = !cfg!(target_os = "android")
                    || result.with(|value| matches!(value, Some(Ok(()))));
                action_button(
                    "我已妥善保存",
                    ButtonVariant::Secondary,
                    saved && !choosing_or_saving.get(),
                    move || {
                        passphrase.set(String::new().into());
                        confirm.set(String::new().into());
                        send(Action::RecoverySaved);
                    },
                    p,
                )
                .self_start()
            })
        }))
        .into_element()
}

/// Verification is also available before admission; the fields live only as
/// long as the form and are cleared before dispatch.
pub(super) fn offline_verification(
    state: Signal<Snapshot>,
    send: Dispatch,
    p: UiPalette,
) -> AnyElement {
    let open = signal(false);
    view()
        .flex_col()
        .gap(px(10.0))
        .child(verification_result(state, p))
        .child(dynamic(move || {
            action_button(
                "验证离线恢复卡",
                ButtonVariant::Secondary,
                !secret_job_running(state),
                move || open.set(true),
                p,
            )
            .self_start()
        }))
        .child(when(
            move || open.get(),
            move || {
                let close = move || open.set(false);
                modal_backdrop_card("验证离线恢复卡", close, p)
                    .child(verification_form(state, send.clone(), close, p))
                    .into_element()
            },
        ))
        .into_element()
}

fn backup_form(
    state: Signal<Snapshot>,
    send: Dispatch,
    close: impl Fn() + Copy + 'static,
    p: UiPalette,
) -> AnyElement {
    let passphrase = secret_signal();
    let confirm = secret_signal();
    let path = signal(String::new());
    let picker_error = signal(false);
    view()
        .flex_col()
        .gap(px(12.0))
        .child(password_pair(passphrase, confirm, p))
        .child(text_field(
            "保存路径",
            "输入文件路径或使用保存窗口",
            path,
            p,
        ))
        .child(
            action_button(
                "选择保存位置",
                ButtonVariant::Secondary,
                true,
                move || {
                    spawn(async move {
                        let dialog = SaveDialog::new()
                            .title("导出换机加密包")
                            .file_name("MioCube-换机加密包.json");
                        match pick_save_path(dialog).await {
                            Ok(Some(chosen)) => {
                                let _ = path.try_set(chosen.to_string_lossy().into_owned());
                                let _ = picker_error.try_set(false);
                            }
                            Ok(None) => (),
                            Err(_) => {
                                let _ = picker_error.try_set(true);
                            }
                        }
                    });
                },
                p,
            )
            .self_start(),
        )
        .child(when(
            move || picker_error.get(),
            move || inline_note("无法打开保存窗口。你可以直接输入文件路径。", Tone::Red, p),
        ))
        .child(
            button_row()
                .child(dynamic(move || {
                    let enabled = !path.with(|s| s.trim().is_empty())
                        && secret_pair_matches(passphrase, confirm)
                        && !secret_job_running(state);
                    let send = send.clone();
                    action_button(
                        "导出加密包",
                        ButtonVariant::Primary,
                        enabled,
                        move || {
                            let path = PathBuf::from(path.get_untracked().trim());
                            let passphrase = take_secret(passphrase);
                            confirm.set(String::new().into());
                            send(Action::ExportEncryptedBackup { path, passphrase });
                            close();
                        },
                        p,
                    )
                }))
                .child(action_button("取消", ButtonVariant::Ghost, true, close, p)),
        )
        .into_element()
}

fn verification_form(
    state: Signal<Snapshot>,
    send: Dispatch,
    close: impl Fn() + Copy + 'static,
    p: UiPalette,
) -> AnyElement {
    let selected_file = signal(None::<PathBuf>);
    let pasted_card = secret_signal();
    let passphrase = secret_signal();
    let picker_error = signal(false);
    view()
        .flex_col()
        .gap(px(12.0))
        .child(text("选择恢复卡文件，或粘贴卡片完整内容。纸质卡留空口令。").text_color(p.text_2))
        .child(
            when(
                move || selected_file.with(Option::is_some),
                move || {
                    button_row()
                        .child(dynamic(move || {
                            selected_file.with(|path| {
                                let path = path.as_ref()?;
                                let name = path.file_name().unwrap_or(path.as_os_str());
                                Some(badge(
                                    format!("已选文件：{}", name.to_string_lossy()),
                                    Tone::Neutral,
                                    p,
                                ))
                            })
                        }))
                        .child(action_button(
                            "清除所选文件",
                            ButtonVariant::Ghost,
                            true,
                            move || selected_file.set(None),
                            p,
                        ))
                },
            )
            .otherwise(move || secret_field("恢复卡内容", pasted_card, p)),
        )
        .child(
            action_button(
                "选择恢复卡文件",
                ButtonVariant::Secondary,
                true,
                move || {
                    spawn(async move {
                        let dialog =
                            OpenDialog::files().filter(FileFilter::new("恢复卡", ["txt", "json"]));
                        match pick_paths(dialog).await {
                            Ok(Some(paths)) => {
                                if let Some(path) = paths.into_iter().next()
                                    && selected_file.try_set(Some(path))
                                {
                                    pasted_card.set(LocalApiSecret::default());
                                    let _ = picker_error.try_set(false);
                                }
                            }
                            Ok(None) => (),
                            Err(_) => {
                                let _ = picker_error.try_set(true);
                            }
                        }
                    });
                },
                p,
            )
            .self_start(),
        )
        .child(when(
            move || picker_error.get(),
            move || inline_note("无法打开文件选择窗口。", Tone::Red, p),
        ))
        .child(secret_field("恢复卡口令（可选）", passphrase, p))
        .child(
            button_row()
                .child(dynamic(move || {
                    let enabled = (selected_file.with(Option::is_some)
                        || pasted_card.with(|card| !card.trim().is_empty()))
                        && !secret_job_running(state);
                    let send = send.clone();
                    action_button(
                        "验证恢复卡",
                        ButtonVariant::Primary,
                        enabled,
                        move || {
                            let source = match selected_file.get_untracked() {
                                Some(path) => RecoveryCardSource::File(path),
                                None => RecoveryCardSource::Pasted(take_secret(pasted_card)),
                            };
                            let passphrase = take_secret(passphrase);
                            send(Action::VerifyRecoveryCard {
                                source,
                                passphrase: (!passphrase.is_empty()).then_some(passphrase),
                            });
                            close();
                        },
                        p,
                    )
                }))
                .child(action_button("取消", ButtonVariant::Ghost, true, close, p)),
        )
        .into_element()
}

fn leave_confirmation(
    state: Signal<Snapshot>,
    send: Dispatch,
    close: impl Fn() + Copy + 'static,
    p: UiPalette,
) -> AnyElement {
    let local = state.with_untracked(|s| s.devices.iter().find(|d| d.own).cloned());
    let Some(local) = local else {
        return inline_note("当前节点身份尚未就绪。", Tone::Amber, p).into_element();
    };
    let id = local.id;
    let required = local.administrator;
    view()
        .flex_col()
        .gap(px(12.0))
        .child(text(
            "将结束本机在当前私有网的成员资格。已保存的文件不会删除。",
        ))
        .child(section_header(
            local.display_name.as_deref().unwrap_or("本机"),
            None,
            p,
        ))
        .child(text(grouped_node_id(&id)).font_family("Consolas, monospace"))
        .child(required.then(|| {
            inline_note(
                "本次退出需要创世签名。如果没有其他保管设备，请先确认恢复卡可用。",
                Tone::Amber,
                p,
            )
        }))
        .child(
            button_row()
                .child(action_button(
                    if required {
                        "单次签名并退出"
                    } else {
                        "确认退出私有网"
                    },
                    ButtonVariant::Danger,
                    true,
                    move || {
                        let allowed = state.with_untracked(|s| {
                            s.devices.iter().any(|d| {
                                d.own
                                    && d.id == id
                                    && d.administrator == required
                                    && (!required || s.holds_genesis)
                            })
                        });
                        close();
                        if allowed {
                            send(Action::Manage(id.clone(), DeviceAction::Leave));
                        }
                    },
                    p,
                ))
                .child(action_button("取消", ButtonVariant::Ghost, true, close, p)),
        )
        .into_element()
}

fn secret_job_running(state: Signal<Snapshot>) -> bool {
    state.with(|s| s.recovery_verification_running || s.backup_export == BackupExportState::Saving)
}

fn backup_status(state: &BackupExportState, p: UiPalette) -> Option<View> {
    Some(match state {
        BackupExportState::Idle => return None,
        BackupExportState::Saving => inline_note("正在生成并写入加密包…", Tone::Blue, p),
        BackupExportState::Saved => inline_note("加密包已保存到所选路径。", Tone::Green, p),
        BackupExportState::Failed(message) => inline_note(
            format!("备份失败：{}", crate::sanitize_diagnostic_text(message)),
            Tone::Red,
            p,
        ),
    })
}

fn verification_result(state: Signal<Snapshot>, p: UiPalette) -> AnyElement {
    let status = computed(move || {
        state.with(|s| {
            (
                s.recovery_verification_running,
                s.recovery_verification.clone(),
            )
        })
    });
    dynamic(move || {
        let (running, result) = status.get();
        if running {
            Some(inline_note("正在离线验证恢复卡…", Tone::Blue, p))
        } else {
            result.as_ref().map(|result| verification_status(result, p))
        }
    })
}

fn verification_status(result: &VerifyRecoveryOutcome, p: UiPalette) -> View {
    if result.ok {
        let detail = result.network_id.map_or_else(
            || "恢复卡验证通过。".into(),
            |id| format!("恢复卡验证通过 · 网络 ID：{} / {}", id.root, id.genesis),
        );
        return inline_note(detail, Tone::Green, p);
    }
    // Only show recognized, non-sensitive failure classes. Do not echo the
    // input, path, passphrase or a host's unstructured error into this view.
    let message = match result.message.as_str() {
        "invalid recovery card or passphrase" => "恢复卡或口令不正确，请核对后重试。",
        "could not read the selected recovery card" => "无法读取所选恢复卡，请重新选择文件。",
        "recovery card input is too large" => "恢复卡内容过长，请检查选中的文件或粘贴内容。",
        "invalid recovery card text" => "恢复卡不是有效的文本文件。",
        "后台服务控制连接尚未就绪。" => "后台服务尚未连接，请稍后重试。",
        _ => "恢复卡验证失败。请检查文件和口令后重试。",
    };
    inline_note(message, Tone::Red, p)
}

fn password_pair(
    passphrase: Signal<LocalApiSecret>,
    confirm: Signal<LocalApiSecret>,
    p: UiPalette,
) -> View {
    let strength = computed(move || {
        passphrase
            .with(|value| (!value.is_empty()).then(|| password_strength_score(value.as_str())))
    });
    let mismatch = computed(move || {
        confirm.with(|again| {
            !again.is_empty() && passphrase.with(|value| value.as_str() != again.as_str())
        })
    });
    view()
        .flex_col()
        .gap(px(10.0))
        .child(secret_field("设置加密口令（至少 8 个字符）", passphrase, p))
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
                    .child(text(format!("口令强度：{label}")).text_color(p.text_2))
                    .child(progress_bar(f32::from(score) / 100.0, fill, p))
            })
        }))
        .child(secret_field("再次输入加密口令", confirm, p))
        .child(when(
            move || mismatch.get(),
            move || inline_note("两次输入的口令不一致。", Tone::Amber, p),
        ))
}

fn secret_pair_matches(first: Signal<LocalApiSecret>, second: Signal<LocalApiSecret>) -> bool {
    first.with(|value| {
        value.encode_utf16().count() >= 8 && second.with(|again| value.as_str() == again.as_str())
    })
}

fn secret_signal() -> Signal<LocalApiSecret> {
    signal_with(LocalApiSecret::default(), SignalEquals::Never)
}

fn take_secret(secret: Signal<LocalApiSecret>) -> LocalApiSecret {
    let mut value = LocalApiSecret::default();
    secret.update(|source| std::mem::swap(&mut value, source));
    value
}

fn take_secret_if_open(secret: Signal<LocalApiSecret>) -> Option<LocalApiSecret> {
    let value = secret.try_get()?;
    secret.set(LocalApiSecret::default());
    Some(value)
}

fn secret_field(label: &'static str, value: Signal<LocalApiSecret>, p: UiPalette) -> View {
    field_label(label, p).child(
        style_input(input(), p)
            .label(label)
            .masked(true)
            .value(move || value.with(|value| value.as_str().to_owned()))
            .on_change(move |text: &str| value.set(text.to_owned().into())),
    )
}

fn style_input(input: nsh_base::Input, p: UiPalette) -> nsh_base::Input {
    input
        .w_full()
        .h(px(34.0))
        .px(px(10.0))
        .rounded(px(7.0))
        .border_1()
        .border_color(p.border_strong)
        .bg(p.bg_card)
        .text_color(p.text_1)
        .focus(|style| style.border_color(p.accent))
}

pub(super) fn text_field(
    label: &'static str,
    placeholder: &'static str,
    value: Signal<String>,
    p: UiPalette,
) -> View {
    field_label(label, p).child(
        style_input(input(), p)
            .label(label)
            .placeholder(placeholder)
            .value(move || value.get())
            .on_change(move |text: &str| value.set(text.to_owned())),
    )
}

fn field_label(label: &'static str, p: UiPalette) -> View {
    view().flex_col().gap(px(6.0)).child(
        text(label)
            .font_weight(FontWeight::MEDIUM)
            .text_color(p.text_1),
    )
}

pub(super) fn button_row() -> View {
    view().flex_row().flex_wrap().items_center().gap(px(8.0))
}

pub(super) fn gallery_icon(icon: UiIcon, p: UiPalette) -> View {
    view()
        .size(px(42.0))
        .rounded(px(12.0))
        .items_center()
        .justify_center()
        .bg(p.accent_soft)
        .child(icon_view(icon, 22.0, p.accent))
}

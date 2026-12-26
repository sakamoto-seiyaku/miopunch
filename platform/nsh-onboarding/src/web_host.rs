//! Browser capabilities use the same Rust shell, palette and node owner as
//! native. Never mount a native-only route (including via a stale detail).
use super::*;
use crate::{
    node::Device,
    recovery_v3::{button_row, text_field},
    ui_kit::{Tone, badge, card, grouped_node_id, page_header, section_header},
};
use miocube_types::{device::DeviceAction, host_ipc::LocalApiSecret};
use nsh_base::{ButtonElement, input};
use serde_json::{Value, json};

nsh_platform_web::rust_app!(vec![crate::ui_registry()], crate::root());

pub(crate) const SERVICES: [(&str, &str); 5] = [
    ("files", "文件"),
    ("terminal", "终端"),
    ("web", "内网 Web"),
    ("tcp_forward", "TCP 请求"),
    ("udp_forward", "UDP 数据报"),
];

fn rows(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn string(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn stack() -> View {
    view().flex_col().gap(px(14.0)).min_w(px(0.0))
}

fn section(title: impl AsRef<str>, p: UiPalette) -> View {
    card(p).child(section_header(title, None, p))
}

fn note(label: impl AsRef<str>, p: UiPalette) -> Text {
    text(label.as_ref().to_owned())
        .text_size(px(12.5))
        .text_color(p.text_2)
}

fn press(label: &str, p: UiPalette, run: impl Fn() + 'static) -> ButtonElement {
    action_button(label, ButtonVariant::Secondary, true, run, p)
}

// Drafts live outside the dynamic service panels. A receipt names an edit,
// never its contents (even editing away and back produces a new version).
#[derive(Clone, Default, PartialEq)]
struct LineDraft {
    edit: usize,
    text: String,
}

impl LineDraft {
    fn new(text: &str) -> Self {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        Self {
            edit: NEXT.fetch_add(1, Ordering::Relaxed),
            text: text.into(),
        }
    }
}

fn exchange_result(replies: &Value, peer: &str, protocol: &str) -> String {
    let Some(row) = rows(replies)
        .iter()
        .find(|row| row["peer"] == peer && row["protocol"] == protocol)
    else {
        return String::new();
    };
    let target = string(&row["target"]);
    match string(&row["state"]) {
        "pending" => format!("{target} · 正在等待回复…"),
        "error" => format!("{target} · {}", string(&row["error"])),
        "received" => {
            let bytes = &row["bytes"];
            let preview = if row["truncated"] == true {
                "（仅预览前 4096 字节）"
            } else {
                ""
            };
            let text = string(&row["text"]);
            format!("{target} · 收到 {bytes} 字节{preview}\n{text}")
        }
        _ => String::new(),
    }
}

impl Ui {
    pub(super) fn screen_region(self) -> AnyElement {
        let phase = computed(move || self.state.with(|s| s.stage.clone()));
        dynamic(move || {
            let p = self.palette();
            match phase.get() {
                Stage::Ready => self.workbench(),
                stage => self.scrolling_page(self.entry(stage, p).into_element()),
            }
        })
        .into_element()
    }

    fn command(self, label: &str, name: &'static str, arg: Value, p: UiPalette) -> ButtonElement {
        press(label, p, move || self.send(Action::Web(name, arg.clone())))
    }

    fn entry(self, stage: Stage, p: UiPalette) -> View {
        let body = stack()
            .max_w(px(560.0))
            .w_full()
            .self_center()
            .child(page_header(
                "MioCube",
                Some("浏览器版".into()),
                Some(view().child(icon_view(UiIcon::Devices, 24.0, p.accent))),
                p,
            ));
        let link = signal(String::new());
        let alias = signal(String::new());
        let invitation = || text_field("邀请链接", "miocube://…", link, p);
        let panel = match stage {
            Stage::New => section("在此浏览器使用 MioCube", p)
                .child(text_field("设备名称", "例如：书房浏览器", alias, p))
                .child(invitation())
                .child(note("支持普通邀请、预授权码链接和来宾邀请。", p))
                .child(
                    button_row()
                        .child(action_button(
                            "加入网络",
                            ButtonVariant::Primary,
                            true,
                            move || {
                                let value = normalize_link(&link.get_untracked());
                                if !valid_link(&value) || value.starts_with("miocube://pair/") {
                                    self.message.set("请输入有效的入网或来宾邀请链接。".into());
                                    return;
                                }
                                self.send(Action::Join {
                                    invitation: value.into(),
                                    alias: alias.get_untracked(),
                                    precode: false,
                                });
                            },
                            p,
                        ))
                        .child(press("创建新网络", p, move || {
                            self.send(Action::Create(alias.get_untracked()))
                        })),
                )
                .child(note(
                    "身份保存在本站。换域名、换浏览器或清除站点数据后无法沿用。",
                    p,
                )),
            Stage::Recovery => self.recovery(true, p),
            Stage::Starting => section("正在读取本地身份…", p),
            Stage::RestoringAuthorization => section("正在核对换机授权", p).child(note(
                "请保持页面打开。MioCube 会联系当前网络成员，核对并保存授权后即可继续。",
                p,
            )),
            Stage::AwaitingApproval => section("申请已送达，正在等待管理员审批", p)
                .child(note(
                    "请让管理员核对设备 ID。重新打开页面可继续当前申请。",
                    p,
                ))
                .child(text(move || {
                    self.state.with(|s| grouped_node_id(string(&s.web["id"])))
                }))
                .child(self.command("继续当前申请", "retry", Value::Null, p)),
            Stage::Contacting if self.state.with(|s| s.guest_mode) => section(
                "来宾邀请尚未兑换",
                p,
            )
            .child(self.command("继续兑换", "redeem", Value::Null, p)),
            Stage::Contacting => section("尚未确认申请送达", p)
                .child(note("请检查网络连接，重试将沿用原申请。", p))
                .child(self.command("重试发送", "retry", Value::Null, p)),
            Stage::Saving => section("正在完成加入", p)
                .child(note("正在接收并保存入网材料。", p))
                .child(self.command("继续接收", "retry", Value::Null, p)),
            Stage::Rejected => section("管理员已拒绝本次申请", p).child(self.command(
                "重新申请",
                "retryManual",
                Value::Null,
                p,
            )),
            Stage::Removed => section("成员资格已结束", p)
                .child(invitation())
                .child(press("重新申请加入原网络", p, move || {
                    self.send(Action::Web("rejoin", json!(link.get_untracked().trim())));
                    link.set(String::new());
                })),
            Stage::GuestEnded => stack().child(dynamic(move || {
                self.state.with(|s| self.guest_departure(&s.web, p))
            })),
            Stage::Down => section("无法打开浏览器节点", p)
                .child(note(
                    "请使用 HTTPS 或 localhost，允许站点存储，并关闭占用此身份的其他页面。",
                    p,
                ))
                .child(self.command("重新打开", "open", Value::Null, p)),
            _ => section("当前身份尚不可用", p)
                .child(note("请核实此设备的授权状态，勿清除站点数据。", p)),
        };
        body.child(panel)
    }

    fn guest_departure(self, web: &Value, p: UiPalette) -> View {
        if web["guest_expired"] == true {
            return section("来宾授权已到期", p);
        }
        let receipt = &web["departure"];
        let mut panel = section("来宾访问已结束", p);
        if receipt["ended_locally"] != true {
            return panel;
        }
        let mut pending = false;
        for row in rows(&receipt["delivery"]) {
            let role = match string(&row["target"]) {
                "issuer" => "签发设备",
                "provider" => "提供设备",
                "issuer_and_provider" => "签发与提供设备",
                _ => continue,
            };
            let status = if row["saved"] == true {
                "已确认保存"
            } else {
                pending = true;
                "尚未确认保存"
            };
            panel = panel
                .child(text(format!("{role} · {status}")))
                .child(note(grouped_node_id(string(&row["node"])), p));
        }
        if pending {
            panel = panel.child(button_row().child(self.command(
                "重新送达退出决定",
                "endGuest",
                receipt["record"].clone(),
                p,
            )));
        }
        panel
    }

    fn recovery(self, export: bool, p: UiPalette) -> View {
        let password = signal_with(LocalApiSecret::default(), SignalEquals::Never);
        let confirm = signal_with(LocalApiSecret::default(), SignalEquals::Never);
        let field = |label: &'static str, secret: Signal<LocalApiSecret>| {
            input()
                .label(label)
                .placeholder(label)
                .masked(true)
                .w_full()
                .h(px(36.0))
                .px(px(10.0))
                .rounded(px(7.0))
                .border_1()
                .border_color(p.border_strong)
                .value(move || secret.with(|s| s.as_str().to_owned()))
                .on_change(move |s: &str| secret.set(s.to_owned().into()))
        };
        let submit = move |name| {
            let secret = password.get_untracked();
            if name == "export"
                && (secret.encode_utf16().count() < 8
                    || secret.as_str() != confirm.get_untracked().as_str())
            {
                self.message
                    .set("请两次输入相同的口令，至少 8 个字符。".into());
                return;
            }
            password.set(LocalApiSecret::default());
            confirm.set(LocalApiSecret::default());
            self.send(Action::Web(name, json!(secret.as_str())));
        };
        let mut panel = section("恢复卡", p)
            .child(note(
                "本地核验只检查卡片与当前网络是否匹配，不恢复权限。",
                p,
            ))
            .child(field("恢复卡口令", password));
        let mut actions = button_row();
        if export {
            panel = panel.child(field("导出时再次输入口令", confirm));
            panel = panel.child(note("请求下载后，请先在设备上找到文件，再确认已保存。", p));
            actions = actions.child(press("导出加密恢复卡", p, move || submit("export")));
        }
        panel = panel.child(actions.child(press("选择文件并核验", p, move || submit("inspect"))));
        panel.child(when(
            move || {
                self.state
                    .with(|s| s.stage == Stage::Recovery && s.web["exported"] == true)
            },
            move || {
                press(
                    "我已确认文件保存完好，进入网络",
                    p,
                    move || self.send(Action::RecoverySaved),
                )
            },
        ))
    }

    pub(super) fn route_page(self, route: Route, p: UiPalette) -> AnyElement {
        // Keep typing, focus and scroll independent of transfer/terminal traffic.
        let web = computed(move || self.state.with(|s| s.web.clone()));
        let panels = computed(move || {
            let mut web = web.get();
            if web["terminal"].get("accepted").is_some() {
                std::sync::Arc::make_mut(&mut web)["terminal"]
                    .as_object_mut()
                    .unwrap()
                    .remove("accepted");
            }
            web
        });
        let model = computed(move || {
            self.state.with(|s| Snapshot {
                scope: s.scope,
                stage: s.stage.clone(),
                administrator: s.administrator,
                holds_genesis: s.holds_genesis,
                guest_mode: s.guest_mode,
                devices: s.devices.clone(),
                requests: s.requests.clone(),
                display_name: s.display_name.clone(),
                web: panels.get(),
                ..Default::default()
            })
        });
        let title = match &route {
            Route::Network => "网络",
            Route::Settings => "设置",
            Route::Device(_) => "设备详情",
            _ => "设备",
        };
        let draft = signal(LineDraft::new(""));
        let receipt = computed(move || {
            self.state.with(|s| {
                let terminal = &s.web["terminal"];
                (
                    terminal["attachment"].as_u64(),
                    terminal["accepted"].as_u64(),
                )
            })
        });
        let attachment = signal(None::<u64>);
        effect(move || {
            let (current, accepted) = receipt.get();
            if current != attachment.get_untracked()
                || draft.with_untracked(|line| accepted == Some(line.edit as u64))
            {
                attachment.set(current);
                draft.set(LineDraft::new(""));
            }
        });
        let body = dynamic(move || {
            model.with(|s| match &route {
                Route::Network => self.web_network(s, p),
                Route::Settings => self.web_settings(s, p),
                Route::Device(id) => self.device(s, id, draft, p),
                _ => self.device_list(s, p),
            })
        });
        view()
            .flex_col()
            .flex_1()
            .min_h(px(0.0))
            .child(page_header(
                title,
                Some("MioCube · 浏览器版".into()),
                None,
                p,
            ))
            .child(when(
                move || self.state.with(|s| s.web["offline"] == true),
                move || inline_note("当前浏览器离线，正在显示本地快照。", Tone::Amber, p),
            ))
            .child(self.scrolling_page(body.into_element()))
            .into_element()
    }

    fn web_settings(self, s: &Snapshot, p: UiPalette) -> View {
        let alias = signal(s.display_name.clone().unwrap_or_default());
        let mut body = stack().child(
            section("本浏览器", p)
                .child(note(grouped_node_id(string(&s.web["id"])), p))
                .child(text_field("设备名称", "输入名称", alias, p))
                .child(button_row().child(press("保存名称", p, move || {
                    self.send(Action::SaveAlias(alias.get_untracked()))
                })))
                .child(note(
                    "关闭标签页会断开连接，不会退出网络。请保留本站数据，重开时将恢复此身份。",
                    p,
                )),
        );
        if !s.guest_mode {
            body = body
                .child(self.notification_settings(p))
                .child(self.recovery(s.holds_genesis, p));
        }
        body
    }

    fn device_list(self, s: &Snapshot, p: UiPalette) -> View {
        let mut body = stack();
        for d in &s.devices {
            let id = d.id.clone();
            let role = if d.own {
                "本浏览器"
            } else if s.guest_mode {
                "服务提供者"
            } else if d.administrator {
                "管理员"
            } else {
                "成员"
            };
            let mut actions = button_row().child(badge(role, Tone::Blue, p));
            if !d.own {
                actions = actions.child(press("打开设备", p, move || {
                    self.navigate(Route::Device(id.clone()))
                }));
            }
            body = body.child(
                section(peer_label(&s.devices, &d.id), p)
                    .child(note(grouped_node_id(&d.id), p))
                    .child(actions),
            );
        }
        if s.devices.len() == 1 && !s.guest_mode {
            body =
                body.child(button_row().child(press("前往网络邀请设备", p, move || {
                    self.navigate(Route::Network)
                })));
        }
        if !s.guest_mode || s.web["scope"]["service"] == "files" {
            body = body.child(self.transfers(p));
        }
        body
    }

    fn transfers(self, p: UiPalette) -> View {
        let tasks = computed(move || self.state.with(|s| s.web_tasks.clone()));
        let receiving = computed(move || {
            self.state.with(|s| {
                (
                    s.web_receiving,
                    s.web["services"]["services"][0]["capable"] == true,
                )
            })
        });
        section("文件传输", p)
            .child(note(
                "接收仅在本次打开期间启用。文件先存入本站私有存储，需另行下载到设备。",
                p,
            ))
            .child(dynamic(move || {
                let (enabled, capable) = receiving.get();
                button_row().child(if capable {
                    self.command(
                        if enabled {
                            "停止接收"
                        } else {
                            "启用接收"
                        },
                        "receive",
                        json!(!enabled),
                        p,
                    )
                } else {
                    action_button("平台不支持文件存储", ButtonVariant::Ghost, false, || {}, p)
                })
            }))
            .child(each(
                tasks,
                |task| string(&task["id"]).to_owned(),
                move |task, _| dynamic(move || task.with(|task| self.transfer_row(task, p))),
            ))
    }

    fn transfer_row(self, task: &Value, p: UiPalette) -> View {
        #[cfg(test)]
        tests::ROW_BUILDS.with(|count| count.set(count.get() + 1));
        let receive = task["direction"] == "receive";
        let status = string(&task["state"]);
        let id = &task["id"];
        let mut controls = button_row();
        let label = match status {
            "awaiting_approval" if receive => {
                controls = controls
                    .child(self.command("接收", "accept", id.clone(), p))
                    .child(self.command("拒绝", "reject", id.clone(), p));
                "等待接收"
            }
            "complete" if receive => {
                let name = &task["receipt"]["saved_name"];
                if name.is_string() {
                    controls =
                        controls.child(self.command("下载到设备", "download", name.clone(), p));
                }
                "已存入本站"
            }
            "complete" => "已发送",
            "cancelled" => "已取消",
            "failed" | "not_sent" => "传输失败",
            "paused" | "interrupted" | "result_unconfirmed" => "传输中断或结果待确认",
            "cancelling" => "正在取消",
            _ => {
                controls = controls.child(self.command("取消", "cancel", id.clone(), p));
                "传输中"
            }
        };
        for action in rows(&task["retained_actions"]) {
            let (label, command) = match string(action) {
                "resume" => ("重选文件续传", "resume"),
                "check_saved" => ("核对结果", "check"),
                "clear_partial" => ("清理半文件", "clearPartial"),
                "abandon" if matches!(status, "paused" | "result_unconfirmed") => {
                    ("放弃发送", "abandon")
                }
                "abandon" => ("移除记录", "abandon"),
                _ => continue,
            };
            controls = controls.child(self.command(label, command, id.clone(), p));
        }
        let reason = match string(&task["error"]) {
            "access_revoked" => Some("未授权或访问已撤销"),
            "service_disabled" => Some("对端未启用文件接收"),
            "integrity_mismatch" => Some("内容校验不匹配"),
            "restart_required" => Some("需要重新发送"),
            "save_failed" => Some("保存失败，请检查存储空间"),
            "rejected" => Some("接收方已拒绝"),
            _ => None,
        };
        stack()
            .child(text(format!("{} · {label}", string(&task["name"]))))
            .child(note(
                format!(
                    "{} · {} / {} 字节",
                    short_id(string(&task["peer"])),
                    task["bytes"],
                    task["size"]
                ),
                p,
            ))
            .child(reason.map(|line| note(line, p)))
            .child(controls)
    }

    fn device(self, s: &Snapshot, id: &str, draft: Signal<LineDraft>, p: UiPalette) -> View {
        let mut body = stack().child(button_row().child(press("返回设备", p, move || {
            self.navigate(Route::Devices)
        })));
        if !s.devices.iter().any(|d| d.id == id && !d.own) {
            return body.child(note("此设备已不在网络中。", p));
        }
        let mut heading =
            section(peer_label(&s.devices, id), p).child(note(grouped_node_id(id), p));
        if !s.guest_mode {
            heading = heading.child(button_row().child(self.command(
                "同步服务权限",
                "sync",
                json!(id),
                p,
            )));
        }
        body = body.child(heading);
        if !s.guest_mode {
            body = body.child(self.notification_device(id, p));
            let desktop = &s.web["desktop"];
            let panel = section("桌面串流", p);
            body = body.child(if desktop["peer"] == id {
                panel.child(note(string(&desktop["status"]), p)).child(
                    button_row()
                        .child(self.command("继续观看", "desktopResume", json!(id), p))
                        .child(self.command("断开串流", "desktopClose", json!(id), p)),
                )
            } else if desktop["peer"].is_string() {
                panel.child(note("请先断开另一台设备的桌面串流。", p))
            } else if let Some(reason) = desktop["unavailable"]
                .as_str()
                .or_else(|| unavailable(s, id, "desktop_stream"))
            {
                panel.child(note(reason, p))
            } else {
                panel.child(button_row().child(self.command(
                    "观看桌面",
                    "desktopOpen",
                    json!(id),
                    p,
                )))
            });
        }
        for (service, label) in SERVICES {
            if s.guest_mode && s.web["scope"]["service"] != service {
                continue;
            }
            let mut panel = section(label, p);
            if let Some(reason) = unavailable(s, id, service) {
                panel = panel.child(note(reason, p));
            } else {
                let peer = id.to_owned();
                panel = panel.child(match service {
                    "files" => {
                        button_row().child(self.command("选择文件并发送", "send", json!(id), p))
                    }
                    "terminal" => self.terminal(s, peer, draft, p),
                    "web" => {
                        let url = signal(String::new());
                        stack()
                            .child(text_field("内网地址", "https://…", url, p))
                            .child(button_row().child(press("打开隔离预览", p, move || {
                                self.send(Action::Web(
                                    "web",
                                    json!({"peer":peer,"url":url.get_untracked()}),
                                ))
                            })))
                    }
                    _ => self.exchange(peer, service, p),
                });
            }
            body = body.child(panel);
        }
        if !s.guest_mode || s.web["scope"]["service"] == "files" {
            body = body.child(self.transfers(p));
        }
        body
    }

    fn terminal(self, s: &Snapshot, peer: String, draft: Signal<LineDraft>, p: UiPalette) -> View {
        let session = &s.web["terminal"];
        let line = signal(String::new());
        if session.is_null() {
            return stack()
                .child(text_field("工作区 ID", "留空创建工作区", line, p))
                .child(button_row().child(press("连接终端", p, move || {
                    self.send(Action::Web(
                        "terminal",
                        json!({"peer":peer,"workspace":line.get_untracked()}),
                    ))
                })));
        }
        if session["peer"] != peer {
            return button_row().child(self.command(
                "分离其他设备的终端",
                "detach",
                session["peer"].clone(),
                p,
            ));
        }
        let attachment = session["attachment"].clone();
        let detach = self.command("分离", "detach", json!(peer), p);
        stack()
            .child(note(
                format!(
                    "工作区 {} · 分离后保留工作区",
                    string(&session["workspace"])
                ),
                p,
            ))
            .child(scroll().h(px(240.0)).child(text(move || {
                self.state.with(|s| s.terminal_output.to_string())
            })))
            .child(
                input()
                    .label("输入一行")
                    .placeholder("发送时自动回车")
                    .w_full()
                    .h(px(36.0))
                    .px(px(10.0))
                    .rounded(px(7.0))
                    .border_1()
                    .border_color(p.border_strong)
                    .bg(p.bg_card)
                    .text_color(p.text_1)
                    .focus(|style| style.border_color(p.accent))
                    .value(move || draft.with(|line| line.text.clone()))
                    .on_change(move |text: &str| draft.set(LineDraft::new(text))),
            )
            .child(
                button_row()
                    .child(press("发送", p, move || {
                        let line = draft.get_untracked();
                        self.send(Action::Web(
                            "input",
                            json!({
                                "peer":peer, "attachment":attachment,
                                "line":line.text, "edit":line.edit
                            }),
                        ));
                    }))
                    .child(detach),
            )
    }

    fn exchange(self, peer: String, service: &'static str, p: UiPalette) -> View {
        let target = signal(String::new());
        let payload = signal(String::new());
        let size = signal("64".to_owned());
        let protocol = if service == "tcp_forward" {
            "tcp"
        } else {
            "udp"
        };
        let output_peer = peer.clone();
        let mut form = stack()
            .child(text_field("目标地址", "127.0.0.1:8080", target, p))
            .child(text_field("请求文本", "最多 4096 字节", payload, p));
        if protocol == "tcp" {
            form = form.child(text_field("响应字节数", "0–4096", size, p));
        } else {
            form = form.child(note("接收一个完整数据报，最多预览 4096 字节。", p));
        }
        form.child(button_row().child(press("发送一次", p, move || {
            let mut request = json!({
                "peer":peer, "protocol":protocol, "target":target.get_untracked().trim(),
                "input":payload.get_untracked()
            });
            if protocol == "tcp" {
                request["size"] = json!(size.get_untracked());
            }
            self.send(Action::Web("forward", request));
        })))
        .child(text(move || {
            self.state
                .with(|s| exchange_result(&s.web_forward, &output_peer, protocol))
        }))
    }

    fn web_network(self, s: &Snapshot, p: UiPalette) -> View {
        let mut body = stack().child(
            section("当前网络", p).child(note(grouped_node_id(string(&s.web["network"])), p)),
        );
        if s.guest_mode {
            let scope = &s.web["scope"];
            return body.child(
                section("来宾访问", p)
                    .child(note(
                        format!("仅限 {} · 到期后自动结束", string(&scope["service"])),
                        p,
                    ))
                    .child(button_row().child(self.command(
                        "结束来宾访问",
                        "endGuest",
                        Value::Null,
                        p,
                    ))),
            );
        }
        if s.administrator {
            body = body.child(
                section("邀请设备", p).child(
                    button_row()
                        .child(press("邀请申请加入", p, move || {
                            self.send(Action::Invite)
                        }))
                        .child(press(
                            "签发预授权码 · 1 小时 1 次",
                            p,
                            move || {
                                self.send(Action::CreatePrecode {
                                    note: None,
                                    ttl_secs: 3600,
                                    max_uses: 1,
                                })
                            },
                        )),
                ),
            );
            for request in &s.requests {
                let decide = |label: &str, approve| {
                    let peer = request.applicant.clone();
                    let id = request.id.clone();
                    press(label, p, move || {
                        self.send(Action::Decide(peer.clone(), id.clone(), approve))
                    })
                };
                body = body.child(
                    section(request.display_name.as_deref().unwrap_or("待审批设备"), p)
                        .child(note(
                            "请与申请人核对完整设备 ID。批准加入不会自动授权共享服务。",
                            p,
                        ))
                        .child(text(grouped_node_id(&request.applicant)))
                        .child(
                            button_row()
                                .child(decide("批准加入", true))
                                .child(decide("拒绝", false)),
                        ),
                );
            }
        }
        for item in rows(&s.web["device_operations"]["operations"]) {
            if item["stage"] == "awaiting_confirmation" {
                body = body.child(self.operation(s, item, p));
            }
        }
        for d in &s.devices {
            let mut member = section(peer_label(&s.devices, &d.id), p)
                .child(note(grouped_node_id(&d.id), p))
                .child(button_row().child(badge(
                    if d.administrator {
                        "管理员"
                    } else {
                        "成员"
                    },
                    Tone::Neutral,
                    p,
                )));
            if s.administrator && !d.own {
                let propose = |label: &str, action| {
                    let id = d.id.clone();
                    press(label, p, move || {
                        self.send(Action::Manage(id.clone(), action))
                    })
                };
                member = member.child(
                    button_row()
                        .child(if d.administrator {
                            propose("提议降为成员", DeviceAction::DemoteAdministrator)
                        } else {
                            propose("提议任命管理员", DeviceAction::AppointAdministrator)
                        })
                        .child(propose("提议移除", DeviceAction::RemoveMember)),
                );
            }
            if d.own || s.administrator {
                let expanded = signal(false);
                let id = d.id.clone();
                member = member
                    .child(button_row().child(press("服务权限与来宾", p, move || {
                        expanded.update(|v| *v = !*v)
                    })))
                    .child(when(expanded, move || {
                        self.state.with_untracked(|s| {
                            s.devices
                                .iter()
                                .find(|peer| peer.id == id)
                                .map(|peer| self.acl(s, peer, p))
                        })
                    }));
            }
            body = body.child(member);
        }
        for guest in rows(&s.web["services"]["guests"]) {
            if guest["service"] == "notifications"
                || !(s.administrator
                    || guest["provider"] == s.web["id"]
                    || guest["issuer"] == s.web["id"])
            {
                continue;
            }
            let phase = match string(&guest["phase"]) {
                "ended" => "已结束",
                "expired" => "已到期",
                "active" => "有效",
                "pending" => "待兑换",
                "inactive" => "当前不可用",
                _ => "状态待更新",
            };
            let provider = peer_label(&s.devices, string(&guest["provider"]));
            let mut panel = section(
                format!("来宾邀请 · {provider} · {}", string(&guest["service"])),
                p,
            )
            .child(note(grouped_node_id(string(&guest["invitation"])), p))
            .child(text(phase));
            if guest["can_revoke"] == true {
                panel = panel.child(button_row().child(self.command(
                    "撤销邀请",
                    "revoke",
                    guest["invitation"].clone(),
                    p,
                )));
            }
            body = body.child(panel);
        }
        body
    }

    fn operation(self, s: &Snapshot, item: &Value, p: UiPalette) -> View {
        let id = &item["operation"]["id"];
        let description = &item["operation"]["description"];
        let target = string(&description["target"]);
        let action = match string(&description["action"]) {
            "appoint-administrator" => "任命管理员",
            "demote-administrator" => "降为成员",
            "remove-member" => "移除成员",
            "leave" => "退出网络",
            _ => return view(),
        };
        let mut panel = section(format!("待确认 · {action}"), p)
            .child(note(
                format!(
                    "发起者：{}",
                    grouped_node_id(string(&description["initiator"]))
                ),
                p,
            ))
            .child(text(format!("目标：{}", grouped_node_id(target))));
        if item["requires_genesis"] != true {
            return panel.child(button_row().child(self.command(
                "确认执行",
                "execute",
                id.clone(),
                p,
            )));
        }
        let routes = &item["confirmation_routes"];
        if !id.is_string() || routes["operation"] != *id {
            return panel.child(note("确认路径不可用，请刷新后重试。", p));
        }
        if routes["confirm_here"] == true {
            panel = panel.child(button_row().child(self.command(
                "在本机确认",
                "confirm",
                id.clone(),
                p,
            )));
        }
        if !rows(&routes["request"]).is_empty() || !rows(&routes["collect"]).is_empty() {
            panel = panel.child(note(
                "请选择保管创世凭证的成员设备。对方确认后，可取回本次操作的结果。",
                p,
            ));
        }
        for d in s.devices.iter().filter(|d| !d.own) {
            let listed = |key: &str| rows(&routes[key]).iter().any(|peer| peer == d.id.as_str());
            let request = listed("request");
            let collect = listed("collect");
            if !request && !collect {
                continue;
            }
            let args = json!({"id":id,"peer":d.id});
            let mut row = button_row().child(note(
                format!("{} · {}", peer_label(&s.devices, &d.id), short_id(&d.id)),
                p,
            ));
            if request {
                row = row.child(self.command("请求确认", "requestConfirmation", args.clone(), p));
            }
            if collect {
                row = row.child(self.command("取回结果", "collect", args, p));
            }
            panel = panel.child(row);
        }
        panel
    }

    fn acl(self, s: &Snapshot, d: &Device, p: UiPalette) -> View {
        let mut editor = stack();
        for (service, label) in SERVICES.into_iter().chain([("notifications", "通知同步")]) {
            if (d.own && service != "files") || (s.guest_mode && service == "notifications") {
                continue;
            }
            let policy = service_row(s, "policies", &d.id, service);
            // The complete policy list omits keys without any history.
            // A present row must carry its revision, including explicit null.
            let revision = if policy.is_null() {
                &Value::Null
            } else if let Some(revision) = policy.get("revision") {
                revision
            } else {
                editor = editor.child(note(format!("{label}：请先同步服务权限。"), p));
                continue;
            };
            let rule = &policy["rule"];
            let change = |label: &str, peer: Option<&str>, allow| {
                self.command(
                    label,
                    "rule",
                    json!({
                        "provider":d.id, "service":service, "revision":revision,
                        "peer":peer, "allow":allow
                    }),
                    p,
                )
            };
            let mut group = stack().child(text(label).font_weight(FontWeight::SEMIBOLD));
            for peer in s.devices.iter().filter(|peer| peer.id != d.id) {
                let granted = allowed(rule, &peer.id);
                group = group.child(
                    button_row()
                        .child(note(peer_label(&s.devices, &peer.id), p))
                        .child(change(
                            if granted { "撤销授权" } else { "授权" },
                            Some(&peer.id),
                            !granted,
                        )),
                );
            }
            if service == "notifications" {
                editor = editor.child(group);
                continue;
            }
            let guests = rule["guests"] == true;
            let mut buttons = button_row().child(change(
                if guests {
                    "关闭来宾授权"
                } else {
                    "允许来宾邀请"
                },
                None,
                !guests,
            ));
            if guests {
                buttons = buttons.child(self.command(
                    "签发来宾链接 · 1 小时",
                    "guest",
                    json!({"provider":d.id,"service":service}),
                    p,
                ));
            }
            editor = editor.child(group.child(buttons));
        }
        editor
    }
}

fn service_row<'a>(s: &'a Snapshot, key: &str, provider: &str, service: &str) -> &'a Value {
    rows(&s.web["services"][key])
        .iter()
        .find(|row| row["provider"] == provider && row["service"] == service)
        .unwrap_or(&Value::Null)
}

fn allowed(rule: &Value, peer: &str) -> bool {
    rows(&rule["allowed"]).iter().any(|id| id == peer)
        && !rows(&rule["denied"]).iter().any(|id| id == peer)
}

pub(super) fn unavailable(s: &Snapshot, id: &str, service: &str) -> Option<&'static str> {
    let declaration = service_row(s, "declarations", id, service);
    let rule = &service_row(s, "policies", id, service)["rule"];
    if declaration["capable"] == false {
        Some("对端平台不支持")
    } else if declaration["enabled"] == false {
        Some("对端未启用")
    } else if service == "desktop_stream"
        && (declaration["capable"] != true || declaration["enabled"] != true)
    {
        Some("尚未确认对端开启桌面共享，请同步服务权限")
    } else if s.web["offline"] == true {
        Some("浏览器离线")
    } else if !s.guest_mode && !allowed(rule, string(&s.web["id"])) {
        Some(if rule.is_null() {
            "尚未同步服务状态"
        } else {
            "未授权，请联系提供者或管理员"
        })
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        pub(super) static ROW_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[test]
    fn replies_are_scoped_and_empty_datagrams_are_visible() {
        let replies = json!([
            {"peer":"p","protocol":"tcp","target":"127.0.0.1:8002","state":"error","error":"失败"},
            {"peer":"p","protocol":"udp","target":"127.0.0.1:8001","state":"received","bytes":0,"text":""},
            {"peer":"q","protocol":"udp","target":"127.0.0.1:8003","state":"received","bytes":4097,"text":"A","truncated":true}
        ]);
        assert_eq!(
            exchange_result(&replies, "p", "tcp"),
            "127.0.0.1:8002 · 失败"
        );
        assert!(exchange_result(&replies, "p", "udp").contains("收到 0 字节"));
        assert!(exchange_result(&replies, "q", "udp").contains("4097 字节（仅预览前 4096 字节）"));
        assert!(exchange_result(&replies, "q", "tcp").is_empty());
    }

    #[test]
    fn terminal_only_frame_builds_no_transfer_rows() {
        use nsh_core::{ApproxTextEngine, Core, Points, Size, time::Clock};
        use std::{
            sync::OnceLock,
            time::{Duration, SystemTime},
        };

        #[component]
        fn Panel() -> impl IntoElement {
            static WORKER: OnceLock<Worker> = OnceLock::new();
            let worker = WORKER.get_or_init(|| Worker {
                sender: tokio::sync::mpsc::unbounded_channel().0,
                state: Default::default(),
            });
            let ui = Ui::new(
                worker,
                Snapshot {
                    web_tasks: (0..64)
                        .map(|id| json!({"id":id.to_string(), "state":"paused"}).into())
                        .collect(),
                    ..Default::default()
                },
            );
            element::set_interval(Duration::from_secs(1), move || {
                let mut next = ui.state.get_untracked();
                next.terminal_output = "new output".into();
                ui.state.set(next);
            });
            view()
                .child(text(move || {
                    ui.state.with(|s| s.terminal_output.to_string())
                }))
                .child(ui.transfers(ui.palette()))
        }

        let clock = Clock::manual(SystemTime::UNIX_EPOCH);
        let _clock = clock.enter();
        let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.), Points(480.)));
        core.set_content_culling(false);
        ROW_BUILDS.with(|count| count.set(0));
        core.mount_root(&element::Root::of::<Panel>());
        core.commit().unwrap();
        core.run_component_tasks();
        assert_eq!(ROW_BUILDS.with(|count| count.replace(0)), 64);
        clock.advance_to(clock.now() + Duration::from_secs(1));
        core.run_component_tasks();
        let update = core.commit().unwrap();
        assert!(update.items.iter().any(|item| matches!(
            item, nsh_core::MountItem::Text { text, .. } if text.text == "new output"
        )));
        assert_eq!(ROW_BUILDS.with(|count| count.get()), 0);
    }

    #[test]
    fn watch_requires_an_active_declaration_for_this_peer_and_service() {
        let mut snapshot = Snapshot {
            web: json!({"id":"local", "services":{"policies":[{
                "provider":"peer", "service":"desktop_stream", "rule":{"allowed":["local"]}
            }]}})
            .into(),
            ..Snapshot::default()
        };
        for declarations in [
            json!([]),
            json!([{"provider":"other","service":"desktop_stream","capable":true,"enabled":true}]),
            json!([{"provider":"peer","service":"files","capable":true,"enabled":true}]),
            json!([{"provider":"peer","service":"desktop_stream","enabled":true}]),
            json!([{"provider":"peer","service":"desktop_stream","capable":true,"enabled":false}]),
            json!([{"provider":"peer","service":"desktop_stream","capable":false,"enabled":true}]),
        ] {
            std::sync::Arc::make_mut(&mut snapshot.web)["services"]["declarations"] = declarations;
            assert!(unavailable(&snapshot, "peer", "desktop_stream").is_some());
        }
        std::sync::Arc::make_mut(&mut snapshot.web)["services"]["declarations"] = json!([{
            "provider":"peer","service":"desktop_stream","capable":true,"enabled":true
        }]);
        assert_eq!(unavailable(&snapshot, "peer", "desktop_stream"), None);
        std::sync::Arc::make_mut(&mut snapshot.web)["services"]["policies"] = json!([]);
        assert!(unavailable(&snapshot, "peer", "desktop_stream").is_some());
    }
}

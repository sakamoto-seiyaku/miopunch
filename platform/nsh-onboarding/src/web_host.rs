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

nsh_platform_web::rust_app!(vec![nsh_base::registry()], crate::root());

const SERVICES: [(&str, &str); 5] = [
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

impl Ui {
    pub(super) fn screen_region(self) -> AnyElement {
        let p = UiPalette::light();
        let phase = computed(move || self.state.with(|s| s.stage.clone()));
        dynamic(move || match phase.get() {
            Stage::Ready => self.workbench(),
            stage => self.scrolling_page(self.entry(stage, p).into_element()),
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
                                link.set(String::new());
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
            Stage::AwaitingApproval => section("正在等待审批或接收入网材料", p)
                .child(note(
                    "请让管理员核对设备 ID。重新打开页面可继续当前申请。",
                    p,
                ))
                .child(text(move || {
                    self.state.with(|s| grouped_node_id(string(&s.web["id"])))
                }))
                .child(self.command("继续当前申请", "retry", Value::Null, p)),
            Stage::Contacting => section("来宾邀请尚未兑换", p).child(self.command(
                "继续兑换",
                "redeem",
                Value::Null,
                p,
            )),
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
            Stage::GuestEnded => section("来宾授权已结束或过期", p),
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
        let model = computed(move || {
            let mut s = self.state.get();
            s.message.clear();
            for key in ["files", "message", "forward", "replaced"] {
                s.web[key] = Value::Null;
            }
            if s.web["terminal"].is_object() {
                s.web["terminal"]["output"] = Value::Null;
            }
            s
        });
        let title = match &route {
            Route::Network => "网络",
            Route::Settings => "设置",
            Route::Device(_) => "设备详情",
            _ => "设备",
        };
        let body = dynamic(move || {
            model.with(|s| match &route {
                Route::Network => self.web_network(s, p),
                Route::Settings => self.web_settings(s, p),
                Route::Device(id) => self.device(s, id, p),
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
            body = body.child(self.recovery(s.holds_genesis, p));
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
        let files = computed(move || self.state.with(|s| s.web["files"].clone()));
        section("文件传输", p)
            .child(note(
                "接收仅在本次打开期间启用。文件先存入本站私有存储，需另行下载到设备。",
                p,
            ))
            .child(dynamic(move || {
                let files = files.get();
                let enabled = files["enabled"] == true;
                let capable = self
                    .state
                    .with(|s| s.web["services"]["services"][0]["capable"] == true);
                let mut tasks = stack().child(button_row().child(if capable {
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
                }));
                for task in rows(&files["tasks"]) {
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
                                controls = controls.child(self.command(
                                    "下载到设备",
                                    "download",
                                    name.clone(),
                                    p,
                                ));
                            }
                            "已存入本站"
                        }
                        "complete" => "已发送",
                        "cancelled" => "已取消",
                        "failed" | "not_sent" => "传输失败",
                        "paused" | "interrupted" | "result_unconfirmed" => {
                            if !receive && status == "paused" && task["error"] != "restart_required"
                            {
                                controls = controls.child(self.command(
                                    "重选文件续传",
                                    "resume",
                                    id.clone(),
                                    p,
                                ));
                            }
                            "传输中断或结果待确认"
                        }
                        _ => {
                            controls =
                                controls.child(self.command("取消", "cancel", id.clone(), p));
                            "传输中"
                        }
                    };
                    if !receive
                        && task["can_check_saved"] == true
                        && matches!(status, "paused" | "result_unconfirmed")
                    {
                        controls = controls.child(self.command("核对结果", "check", id.clone(), p));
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
                    tasks = tasks.child(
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
                            .child(controls),
                    );
                }
                tasks
            }))
    }

    fn device(self, s: &Snapshot, id: &str, p: UiPalette) -> View {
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
            let desktop = &s.web["desktop"];
            let panel = section("桌面串流", p);
            body = body.child(if desktop["peer"] == id {
                panel.child(note(string(&desktop["status"]), p)).child(
                    button_row()
                        .child(self.command("继续观看", "desktopOpen", json!(id), p))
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
                    "terminal" => self.terminal(s, peer, p),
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

    fn terminal(self, s: &Snapshot, peer: String, p: UiPalette) -> View {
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
                self.state
                    .with(|s| string(&s.web["terminal"]["output"]).to_owned())
            })))
            .child(text_field("输入一行", "发送时自动回车", line, p))
            .child(
                button_row()
                    .child(press("发送", p, move || {
                        self.send(Action::Web(
                            "input",
                            json!({"peer":peer,"line":line.get_untracked()}),
                        ));
                        line.set(String::new());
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
        stack()
            .child(text_field("目标地址", "主机:端口", target, p))
            .child(text_field("请求文本", "最多 4096 字节", payload, p))
            .child(text_field("响应字节数", "1–4096", size, p))
            .child(button_row().child(press("发送一次", p, move || {
                self.send(Action::Web(
                    "forward",
                    json!({
                        "peer":peer, "protocol":protocol, "target":target.get_untracked(),
                        "input":payload.get_untracked(), "size":size.get_untracked()
                    }),
                ))
            })))
            .child(text(move || {
                self.state.with(|s| {
                    let reply = &s.web["forward"];
                    if reply["peer"] == output_peer && reply["protocol"] == protocol {
                        string(&reply["text"]).to_owned()
                    } else {
                        String::new()
                    }
                })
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
            if guest["ended"] == false
                && (s.administrator
                    || guest["provider"] == s.web["id"]
                    || guest["issuer"] == s.web["id"])
            {
                let provider = peer_label(&s.devices, string(&guest["provider"]));
                body = body.child(
                    section(
                        format!("来宾邀请 · {provider} · {}", string(&guest["service"])),
                        p,
                    )
                    .child(note(grouped_node_id(string(&guest["invitation"])), p))
                    .child(button_row().child(self.command(
                        "撤销邀请",
                        "revoke",
                        guest["invitation"].clone(),
                        p,
                    ))),
                );
            }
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
        if item["requires_genesis"] == true && !s.holds_genesis {
            panel = panel.child(note("需由持有创网凭据的管理员确认。", p));
            for d in s.devices.iter().filter(|d| d.administrator && !d.own) {
                let args = json!({"id":id,"peer":d.id});
                panel = panel.child(
                    button_row()
                        .child(note(peer_label(&s.devices, &d.id), p))
                        .child(self.command("请求确认", "requestConfirmation", args.clone(), p))
                        .child(self.command("取回结果", "collect", args, p)),
                );
            }
            return panel;
        }
        let name = if item["requires_genesis"] == true {
            "confirm"
        } else {
            "execute"
        };
        panel.child(button_row().child(self.command("确认执行", name, id.clone(), p)))
    }

    fn acl(self, s: &Snapshot, d: &Device, p: UiPalette) -> View {
        let mut editor = stack();
        for (service, label) in SERVICES {
            if d.own && service != "files" {
                continue;
            }
            let policy = service_row(s, "policies", &d.id, service);
            let rule = &policy["rule"];
            let change = |label: &str, peer: Option<&str>, allow| {
                self.command(
                    label,
                    "rule",
                    json!({
                        "provider":d.id, "service":service, "revision":policy["revision"],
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

fn unavailable(s: &Snapshot, id: &str, service: &str) -> Option<&'static str> {
    let declaration = service_row(s, "declarations", id, service);
    let rule = &service_row(s, "policies", id, service)["rule"];
    if declaration["capable"] == false {
        Some("对端平台不支持")
    } else if declaration["enabled"] == false {
        Some("对端未启用")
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

//! Settings and the reusable local network check. Host-owned actions stay in the shell.
use crate::{
    Ui,
    diagnostics::sanitize_diagnostic_text,
    node::{self, NetcheckReport, NetcheckState, RuntimeMode},
    ui_kit::{self, ButtonVariant, Tone, UiPalette},
};
use miocube_types::host_ipc::LocalApiNetcheckSummary;
use nsh_core::{
    element::{self, AnyElement, dynamic, when},
    prelude::*,
};
use std::{net::IpAddr, rc::Rc};

/// The shell owns lifecycle, persistence and navigation, including saving preferences.
#[derive(Clone)]
pub struct SettingsCallbacks {
    pub set_close_to_tray: Option<Rc<dyn Fn(bool)>>,
    pub close_interface: Option<Rc<dyn Fn()>>,
    pub open_logs: Rc<dyn Fn()>,
    pub quit: Option<Rc<dyn Fn()>>,
    pub open_diagnostics: Rc<dyn Fn()>,
    pub open_safety: Rc<dyn Fn()>,
}

#[cfg(any(target_os = "android", test))]
pub(super) const ANDROID_BACKGROUND_DETAIL: &str =
    "关闭界面不会停止节点。MioCube 可在 Android 后台运行；在此点击「停止节点」可断开连接。";

#[cfg(any(target_os = "android", test))]
pub(super) fn android_host_controls(
    state: &node::AndroidHostState,
    attached: bool,
) -> (String, Option<bool>) {
    use node::AndroidHostState::*;
    match state {
        Starting => ("正在启动后台节点…".into(), None),
        Running => ("后台节点运行中".into(), Some(false)),
        Stopping => ("正在停止后台节点…".into(), None),
        Stopped => ("后台节点已停止".into(), Some(true)),
        Failed(detail) => (
            format!("后台节点故障：{}", sanitize_diagnostic_text(detail)),
            Some(!attached),
        ),
    }
}

#[cfg(any(target_os = "android", test))]
pub(super) fn android_boot_control(
    boot: Option<&Result<bool, String>>,
    write_error: Option<&str>,
) -> (Option<bool>, Option<String>) {
    let checked = boot.and_then(|boot| boot.as_ref().ok()).copied();
    let error = write_error
        .map(|e| format!("无法保存开机自动启动：{}", sanitize_diagnostic_text(e)))
        .or_else(|| match boot {
            Some(Err(e)) => Some(format!(
                "无法读取开机自动启动：{}",
                sanitize_diagnostic_text(e)
            )),
            _ => None,
        });
    (checked, error)
}

#[cfg(target_os = "android")]
fn android_host_rows(ui: Ui, p: UiPalette) -> View {
    #[cfg(feature = "host-runtime")]
    let sharing = {
        let status = signal(crate::android_stream_host::status());
        element::set_interval(std::time::Duration::from_millis(300), move || {
            let next = crate::android_stream_host::status();
            if status.get_untracked() != next {
                status.set(next);
            }
        });
        ui_kit::row_item(p, true)
            .flex_col()
            .items_start()
            .gap(px(6.0))
            .child(text("本机投屏共享（串流宿主）").font_weight(FontWeight::SEMIBOLD))
            .child(text(move || status.get().1).text_color(p.text_2))
            .child(dynamic(move || {
                let id = status.get().0;
                ui_kit::action_button_sm(
                    if id.is_some() {
                        "停止共享"
                    } else {
                        "声音与控制权限"
                    },
                    ButtonVariant::Secondary,
                    p,
                    move || {
                        if let Some(id) = id {
                            crate::android_stream_host::stop_session(id);
                        } else if let Err(message) = crate::android_bridge::projection_options() {
                            ui.message.set(message);
                        }
                    },
                )
            }))
    };
    #[cfg(not(feature = "host-runtime"))]
    let sharing = view();
    view()
        .flex_col()
        .child(sharing)
        .child(dynamic(move || {
            ui.state.with(|state| {
                let (detail, start) =
                    android_host_controls(&state.android_host_state, state.android_host_attached);
                ui_kit::row_item(p, true)
                    .flex_col()
                    .items_start()
                    .child(text(detail).text_color(p.text_2))
                    .child(start.map(|start| {
                        ui_kit::action_button_sm(
                            if start {
                                "启动节点"
                            } else {
                                "停止节点"
                            },
                            ButtonVariant::Secondary,
                            p,
                            move || {
                                ui.send(if start {
                                    node::Action::ResumeNetwork
                                } else {
                                    node::Action::PauseNetwork
                                })
                            },
                        )
                    }))
            })
        }))
        .child(dynamic(move || {
            ui.state.with(|state| {
                let (checked, error) = android_boot_control(
                    state.auto_start_on_boot.as_ref(),
                    state.auto_start_write_error.as_deref(),
                );
                ui_kit::row_item(p, false)
                    .flex_col()
                    .items_start()
                    .child(text("开机自动启动").font_weight(FontWeight::SEMIBOLD))
                    .child(crate::device_services_v3::service_switch(
                        Some(SharedString::from("开机自动启动")),
                        checked.unwrap_or(true),
                        checked.is_none(),
                        move |on| ui.send(node::Action::SetAutoStartOnBoot(on)),
                        p,
                    ))
                    .child(error.map(|error| ui_kit::inline_note(error, Tone::Amber, p)))
            })
        }))
}

/// Build settings; the shell owns both signals so they survive refresh.
pub fn settings_page(
    ui: Ui,
    callbacks: SettingsCallbacks,
    close_to_tray: Signal<bool>,
    netcheck_expanded: Signal<bool>,
) -> AnyElement {
    let p = ui_kit::palette(false);
    let SettingsCallbacks {
        set_close_to_tray,
        close_interface,
        open_logs,
        quit,
        open_diagnostics,
        open_safety,
    } = callbacks;
    let mode = computed(move || ui.state.with(|s| s.runtime_mode.clone()));
    #[cfg(not(target_os = "android"))]
    let paused = computed(move || ui.state.with(|s| s.network_paused));
    let has_logs = computed(move || crate::diagnostics::log_available(ui));
    let close_available = close_interface.is_some();

    #[cfg(not(target_os = "android"))]
    let network = ui_kit::row_item(p, false)
        .child(setting_label(
            "网络连接",
            "暂停联网会断开连接，保留本机身份与配置。",
            p,
        ))
        .child(dynamic(move || {
            let paused = paused.get();
            let label = if paused {
                "恢复联网"
            } else {
                "暂停联网"
            };
            ui_kit::action_button_sm(label, ButtonVariant::Secondary, p, move || {
                ui.send(if paused {
                    node::Action::ResumeNetwork
                } else {
                    node::Action::PauseNetwork
                })
            })
        }));
    #[cfg(target_os = "android")]
    let network = android_host_rows(ui, p);
    let tray = set_close_to_tray.map(|set_close| {
        ui_kit::row_item(p, false)
            .border_t_1()
            .border_color(p.border)
            .child(setting_label(
                "窗口关闭行为",
                "开启后，关闭窗口会将 MioCube 收入托盘。",
                p,
            ))
            .child(dynamic(move || {
                let enabled = close_to_tray.get();
                let label = if enabled {
                    "关闭窗口时入托盘：开启"
                } else {
                    "关闭窗口时入托盘：关闭"
                };
                let set_close = set_close.clone();
                ui_kit::action_button_sm(label, ButtonVariant::Secondary, p, move || {
                    set_close(!enabled)
                })
            }))
    });
    let tools = when(
        move || close_available || has_logs.get(),
        move || {
            let close = close_interface.clone().map(|close| {
                ui_kit::action_button_sm("关闭界面", ButtonVariant::Secondary, p, move || {
                    close()
                })
            });
            let logs = open_logs.clone();
            let log_button = dynamic(move || {
                has_logs.get().then(|| {
                    let label = if mode.get().is_service_attached() {
                        "导出脱敏日志"
                    } else {
                        "打开日志"
                    };
                    let logs = logs.clone();
                    ui_kit::action_button_sm(label, ButtonVariant::Secondary, p, move || logs())
                })
            });
            ui_kit::row_item(p, false)
                .border_t_1()
                .border_color(p.border)
                .child(setting_label("后台与日志", "管理本机界面与运行日志。", p))
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(6.0))
                        .child(close)
                        .child(log_button),
                )
        },
    );
    let exit = quit.map(|quit| {
        dynamic(move || {
            let blocker = ui.state.with(|state| state.desktop_exit_blocker());
            let (detail, label) = if mode.get().is_service_attached() {
                (
                    "桌面串流、跨屏键鼠、剪贴板、拖放和定向收文件将暂停。虚拟组网、端口转发和远程终端保持在线；重新打开 MioCube 即恢复桌面应用。",
                    "退出应用（仅保持底层连接）",
                )
            } else {
                #[cfg(target_os = "android")]
                { (ANDROID_BACKGROUND_DETAIL, "关闭界面") }
                #[cfg(not(target_os = "android"))]
                { ("停止本机节点并断开网络连接。", "退出 MioCube") }
            };
            let quit = quit.clone();
            let button = if blocker.is_some() {
                ui_kit::action_button_sm_disabled(label, ButtonVariant::Danger, p)
            } else {
                ui_kit::action_button_sm(label, ButtonVariant::Danger, p, move || quit())
            };
            ui_kit::row_item(p, false)
                .border_t_1()
                .border_color(p.border)
                .child(setting_label("退出应用", blocker.unwrap_or(detail), p))
                .child(button)
        })
    });

    let runtime = view()
        .flex_col()
        .gap(px(8.0))
        .child(ui_kit::section_block_header("运行与窗口", p))
        .child(
            text(move || match mode.get() {
                RuntimeMode::Standalone => {
                    #[cfg(target_os = "android")]
                    { ANDROID_BACKGROUND_DETAIL.to_owned() }
                    #[cfg(not(target_os = "android"))]
                    { "退出 MioCube 会停止本机节点；单进程模式不支持登录前在线及锁屏或 UAC 界面穿透。".to_owned() }
                }
                service => service.summary_line(),
            })
            .text_size(px(12.5))
            .text_color(p.text_2),
        )
        .child(
            ui_kit::row_list(p)
                .child(network)
                .child(tray)
                .child(tools)
                .child(exit),
        );
    let diagnostics =
        ui_kit::row_item(p, true)
            .child(text("本机诊断信息"))
            .child(ui_kit::action_button_sm(
                "诊断与身份",
                ButtonVariant::Secondary,
                p,
                move || open_diagnostics(),
            ));
    let diagnostic_rows = ui_kit::row_list(p).child(diagnostics);
    #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
    let diagnostic_rows =
        diagnostic_rows.child(ui_kit::row_item(p, true).child(text("成员设备连接")).child(
            ui_kit::action_button_sm("链路与测速", ButtonVariant::Secondary, p, move || {
                ui.navigate(crate::Route::Links)
            }),
        ));
    let safety = ui_kit::row_item(p, false)
        .child(text("私有网安全与恢复"))
        .child(ui_kit::action_button_sm(
            "安全与退出网络",
            ButtonVariant::Secondary,
            p,
            move || open_safety(),
        ));

    let workspace_modes = view()
        .flex_col()
        .gap(px(8.0))
        .child(ui_kit::section_block_header("工作台与渐进功能", p))
        .child(
            ui_kit::row_list(p)
                .child(
                    ui_kit::row_item(p, true)
                        .child(setting_label(
                            "开发工作台",
                            "开启后顶栏显示「开发」透镜（远程终端、tmux 会话、端口转发与本机服务暴露），并在日常设备卡片展示终端快捷入口。",
                            p,
                        ))
                        .child(crate::device_services_v3::service_switch(
                            Some(SharedString::from("开发工作台开关")),
                            move || ui.dev_lens_enabled.get(),
                            false,
                            move |enabled| ui.set_dev_lens_enabled(enabled),
                            p,
                        )),
                )
                .child(
                    ui_kit::row_item(p, true)
                        .child(setting_label(
                            "虚拟私网",
                            "开启后顶栏显示「私网」透镜（私网设备地址簿、跨局域网子网与访问控制），并在日常卡片展示私网地址。",
                            p,
                        ))
                        .child(crate::device_services_v3::service_switch(
                            Some(SharedString::from("虚拟私网开关")),
                            move || ui.mesh_lens_enabled.get(),
                            false,
                            move |enabled| ui.set_mesh_lens_enabled(enabled),
                            p,
                        )),
                )
                .child(
                    ui_kit::row_item(p, true)
                        .child(setting_label(
                            "首选终端应用",
                            "点击设备或 tmux 会话时唤起的系统原生终端程序。",
                            p,
                        ))
                        .child(dynamic(move || {
                            let cur = ui.preferred_terminal.get();
                            crate::terminal_launch::TERMINAL_APP_OPTIONS.iter().fold(
                                view().flex_row().flex_wrap().gap(px(5.0)),
                                |row, (id, label)| {
                                    let active = cur == *id;
                                    let next_id = (*id).to_owned();
                                    row.child(ui_kit::action_button_xs(
                                        *label,
                                        if active {
                                            ButtonVariant::Primary
                                        } else {
                                            ButtonVariant::Secondary
                                        },
                                        p,
                                        move || ui.set_preferred_terminal(next_id.clone()),
                                    ))
                                },
                            )
                        })),
                )
                .child(
                    ui_kit::row_item(p, true)
                        .child(setting_label(
                            "本机服务与共享权限",
                            "管理本机 9 项服务总开关、对各成员的授权矩阵以及本机暴露端口白名单。",
                            p,
                        ))
                        .child(ui_kit::action_button_sm(
                            "本机共享 ›",
                            ButtonVariant::Secondary,
                            p,
                            move || {
                                if let Some(own_id) = ui.state.with_untracked(|s| {
                                    s.devices.iter().find(|d| d.own).map(|d| d.id.clone())
                                }) {
                                    ui.open_detail(
                                        own_id,
                                        crate::devices_v3::DeviceDetailTab::LocalServices,
                                    );
                                }
                            },
                        )),
                )
                .child(
                    ui_kit::row_item(p, false)
                        .child(setting_label(
                            "P2P 中继与连接路径",
                            "全局传输通道设置（独立于虚拟私网），控制中继穿透与自定义中继节点。",
                            p,
                        ))
                        .child(ui_kit::action_button_sm(
                            "中继与连接 ›",
                            ButtonVariant::Secondary,
                            p,
                            move || ui.open_network(crate::network_v3::NetworkTab::Relay),
                        )),
                ),
        );

    view()
        .flex_col()
        .gap(px(14.0))
        .child(
            view()
                .sticky()
                .top(px(0.0))
                .flex_shrink_0()
                .mt(px(-18.0))
                .mx(move || {
                    px(if ui.devices_home.width.get() < 780.0 {
                        -14.0
                    } else {
                        -28.0
                    })
                })
                .child(dynamic(move || {
                    let mode_subtitle = match mode.get() {
                        RuntimeMode::Standalone => {
                            #[cfg(target_os = "android")]
                            {
                                "Android 后台服务".to_owned()
                            }
                            #[cfg(not(target_os = "android"))]
                            {
                                "单进程模式".to_owned()
                            }
                        }
                        RuntimeMode::ServiceAttached { .. } => "系统服务模式".to_owned(),
                    };
                    ui_kit::page_header("设置", Some(mode_subtitle), None, p)
                })),
        )
        .child(
            view()
                .flex_col()
                .w_full()
                .max_w(px(900.0))
                .self_center()
                .gap(px(16.0))
                .child(workspace_modes)
                .child(runtime)
                .child(when(
                    move || {
                        ui.state
                            .with(|s| !s.guest_mode && s.stage == node::Stage::Ready)
                    },
                    move || ui.notification_settings(p),
                ))
                .child(netcheck_panel(ui, netcheck_expanded))
                .child(
                    view()
                        .flex_col()
                        .gap(px(8.0))
                        .child(ui_kit::section_block_header("诊断与安全", p))
                        .child(diagnostic_rows.child(safety)),
                )
                .child(
                    view()
                        .flex_col()
                        .gap(px(8.0))
                        .child(ui_kit::section_block_header("开发者选项", p))
                        .child(
                            ui_kit::row_list(p).child(
                                ui_kit::row_item(p, false)
                                    .child(setting_label(
                                        "开发者诊断（Debug）",
                                        "默认关闭。开启后显示底部实时诊断条和页面内的开发诊断信息。",
                                        p,
                                    ))
                                    .child(crate::device_services_v3::service_switch(
                                        Some(SharedString::from("开发者诊断（Debug）开关")),
                                        move || ui.developer_debug.get(),
                                        false,
                                        move |enabled| ui.set_developer_debug(enabled),
                                        p,
                                    )),
                            ),
                        ),
                ),
        )
        .into_element()
}

fn setting_label(title: &'static str, detail: &'static str, p: UiPalette) -> View {
    view()
        .flex_col()
        .flex_1()
        .min_w(px(144.0))
        .gap(px(3.0))
        .child(
            text(title)
                .text_size(px(13.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text_1),
        )
        .child(text(detail).text_size(px(12.5)).text_color(p.text_2))
}

/// Local network check for settings, local device details and the status popover.
/// The caller owns `expanded`, so refresh does not collapse the details.
pub fn netcheck_panel(ui: Ui, expanded: Signal<bool>) -> AnyElement {
    let p = ui_kit::palette(false);
    let summary = text(move || {
        ui.state.with(|state| match &state.netcheck {
            NetcheckState::Idle => "尚未运行网络体检。".to_owned(),
            NetcheckState::Running => "正在运行网络体检…".to_owned(),
            NetcheckState::Failed(error) => {
                format!("体检失败 · {}", sanitize_diagnostic_text(error))
            }
            NetcheckState::Ready(_) => "网络体检已完成。".to_owned(),
        })
    })
    .text_size(px(13.0))
    .text_color(p.text_1);
    view().flex_col().gap(px(8.0))
        .child(ui_kit::section_block_header("本机网络体检", p))
        .child(ui_kit::row_list(p)
            .child(ui_kit::row_item(p, false)
                .child(view().flex_col().flex_1().min_w(px(144.0)).gap(px(6.0))
                    .child(summary)
                    .child(when(
                        move || ui.state.with(|state| state.network_paused),
                        move || ui_kit::inline_note(
                            "联网已暂停；体检仅检查本机，不进行出站探测。此前的结果可能反映暂停前的状态。",
                            Tone::Amber, p),
                    )))
                .child(dynamic(move || {
                    ui.state.with(|state| match &state.netcheck {
                        NetcheckState::Running => ui_kit::action_button_sm_disabled("重新体检", ButtonVariant::Primary, p),
                        status => ui_kit::action_button_sm(
                            if matches!(status, NetcheckState::Idle) { "运行网络体检" } else { "重新体检" },
                            ButtonVariant::Primary, p, move || ui.send(node::Action::RunNetcheck)),
                    })
                })))
            .child(when(
                move || ui.state.with(|state| matches!(state.netcheck, NetcheckState::Ready(_))),
                move || view().flex_col()
                    .child(ui_kit::row_sub_item(p, false).border_t_1().border_color(p.border)
                        .child(text(move || ui.state.with(|state| match &state.netcheck {
                            NetcheckState::Ready(report) => report_summary(report),
                            _ => String::new(),
                        })).text_size(px(12.5)).text_color(p.text_1)))
                    .child(ui_kit::row_sub_item(p, false).border_t_1().border_color(p.border)
                        .child(text(move || ui.state.with(|state| match &state.netcheck {
                            NetcheckState::Ready(report) => report_relays(report),
                            _ => String::new(),
                        })).text_size(px(12.5)).text_color(p.text_2))
                        .child(view().flex_row().flex_wrap().gap(px(6.0))
                            .child(dynamic(move || ui_kit::action_button_xs(
                                if expanded.get() { "收起详情" } else { "展开详情" },
                                ButtonVariant::Soft, p, move || expanded.set(!expanded.get_untracked()),
                            )))
                            .child(ui_kit::action_button_xs(
                                "复制脱敏详情", ButtonVariant::Secondary, p, move || {
                                    if let NetcheckState::Ready(report) =
                                        ui.state.with_untracked(|state| state.netcheck.clone())
                                    {
                                        let _ = element::set_clipboard_text(report_detail(&report));
                                        ui.message.set("已复制脱敏网络体检详情。".into());
                                    }
                                },
                            ))))
                    .child(when(move || expanded.get(), move || {
                        ui_kit::row_sub_item(p, false).border_t_1().border_color(p.border)
                            .child(text(move || ui.state.with(|state| match &state.netcheck {
                                NetcheckState::Ready(report) => report_detail(report),
                                _ => String::new(),
                            })).text_size(px(12.5)).text_color(p.text_2))
                    })),
            )))
        .into_element()
}

fn flag(value: Option<bool>) -> &'static str {
    match value {
        Some(true) => "是",
        Some(false) => "否",
        None => "未知",
    }
}
fn masked(ip: Option<IpAddr>) -> String {
    match ip {
        Some(IpAddr::V4(ip)) => {
            let octets = ip.octets();
            format!("{}.{}.*.*", octets[0], octets[1])
        }
        Some(IpAddr::V6(ip)) => {
            let parts = ip.segments();
            format!("{:x}:{:x}:*", parts[0], parts[1])
        }
        None => "未观测到".into(),
    }
}
fn report_summary(report: &NetcheckReport) -> String {
    let conclusion = match report.summary_code {
        LocalApiNetcheckSummary::DirectReady => "具备直连条件",
        LocalApiNetcheckSummary::SymmetricNatRelayFallback => "NAT 映射随目标变化，可能需要中继",
        LocalApiNetcheckSummary::RelayOnly => "仅观测到中继条件",
        LocalApiNetcheckSummary::UdpRestricted => "UDP 受限",
        LocalApiNetcheckSummary::Offline => "未观测到外网连接",
    };
    format!(
        "{} · UDP {} · IPv4 {} · IPv6 {}\nNAT 映射随目标变化：{} · 端口映射 UPnP / NAT-PMP / PCP：{} / {} / {}",
        conclusion,
        if report.udp_available {
            "可用"
        } else {
            "未确认可用"
        },
        masked(report.ipv4.as_ref().map(|e| e.address.ip())),
        masked(report.ipv6.as_ref().map(|e| e.address.ip())),
        flag(report.mapping_varies_by_dest_ip),
        flag(report.upnp),
        flag(report.nat_pmp),
        flag(report.pcp)
    )
}
fn report_relays(report: &NetcheckReport) -> String {
    relay_lines(report, true)
}

fn relay_lines(report: &NetcheckReport, show_names: bool) -> String {
    use miocube_types::host_ipc::RelayProbeOutcome::*;
    if report.relays.is_empty() {
        return "中继：暂无测量结果".into();
    }
    let mut relays: Vec<_> = report.relays.iter().collect();
    relays.sort_by_key(|r| (r.probe.rtt_ms().is_none(), r.probe.rtt_ms()));
    relays
        .into_iter()
        .enumerate()
        .map(|(index, relay)| {
            let safe_name = sanitize_diagnostic_text(&relay.name);
            let name = if show_names
                && !safe_name.is_empty()
                && safe_name.parse::<IpAddr>().is_err()
                && safe_name
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.'))
            {
                safe_name
            } else {
                format!("中继 {}", index + 1)
            };
            match relay.probe {
                Reachable { rtt_ms } => {
                    let best = if relay.preferred { " · 最佳" } else { "" };
                    format!("{name} · {rtt_ms} ms{best}")
                }
                TimedOut => format!("{name} · 探测超时"),
                Unreachable => format!("{name} · 不可达"),
                NotProbed => format!("{name} · 未探测"),
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}
fn report_detail(report: &NetcheckReport) -> String {
    // Construct an allowlisted export: no endpoint ports, URLs, or raw host messages.
    format!(
        "本机网络体检\n采集时间（Unix 毫秒）：{}\n{}\n本地 IPv4：{} · 本地 IPv6：{}\nNAT 映射随目标变化：{} · NAT 回环：{}\n端口映射 UPnP / NAT-PMP / PCP：{} / {} / {}\n疑似强制门户：{}\n{}",
        report.captured_at_unix_ms,
        report_summary(report),
        flag(report.local_ipv4),
        flag(report.local_ipv6),
        flag(report.mapping_varies_by_dest_ip),
        flag(report.hairpinning),
        flag(report.upnp),
        flag(report.nat_pmp),
        flag(report.pcp),
        flag(report.captive_portal_suspected),
        relay_lines(report, false)
    )
}

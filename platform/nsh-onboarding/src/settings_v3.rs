//! Settings and the reusable local network check. Host-owned actions stay in the shell.
use crate::{
    Ui,
    diagnostics::sanitize_diagnostic_text,
    node::{self, NetcheckReport, NetcheckState, RuntimeMode},
    ui_icons::{UiIcon, icon_view},
    ui_kit::{self, ButtonVariant, Tone},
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

/// Build settings; the shell owns both signals so they survive refresh.
pub fn settings_page(
    ui: Ui,
    callbacks: SettingsCallbacks,
    close_to_tray: Signal<bool>,
    netcheck_expanded: Signal<bool>,
) -> AnyElement {
    let p = ui_kit::palette(false);
    let set_close = callbacks.set_close_to_tray.clone();
    let close = callbacks.close_interface.clone();
    let logs = callbacks.open_logs.clone();
    let quit = callbacks.quit.clone();
    let diagnostics = callbacks.open_diagnostics.clone();
    let safety = callbacks.open_safety.clone();
    view().gap_3()
        .child(view().flex_row().items_center().gap_2()
            .child(icon_view(UiIcon::Settings, 20.0, p.text_1))
            .child(text("设置").text_size(px(18.0))))
        .child(ui_kit::card(p)
            .child(ui_kit::section_header("运行模式", None, p))
            .child(dynamic(move || ui.state.with(|state| match &state.runtime_mode {
                RuntimeMode::Standalone => ui_kit::badge("单进程模式", Tone::Amber, p),
                RuntimeMode::ServiceAttached { .. } => ui_kit::badge("系统服务模式", Tone::Green, p),
            })))
            .child(text(move || ui.state.with(|state| match &state.runtime_mode {
                RuntimeMode::Standalone => "退出 MioCube 会停止本机节点；单进程模式不支持登录前在线及锁屏或 UAC 界面穿透。".to_owned(),
                RuntimeMode::ServiceAttached { .. } => state.runtime_mode.summary_line(),
            })))
            .child(view().flex_row().flex_wrap().gap_2()
                .child(dynamic(move || {
                    let paused = ui.state.with(|state| state.network_paused);
                    ui_kit::action_button(if paused { "恢复联网" } else { "暂停联网" }, ButtonVariant::Secondary, true,
                        move || ui.send(if paused { node::Action::ResumeNetwork } else { node::Action::PauseNetwork }), p)
                }))
                .child(set_close.map(|set_close| dynamic(move || {
                    let enabled = close_to_tray.get();
                    let callback = set_close.clone();
                    ui_kit::action_button(if enabled { "关闭窗口时入托盘：开启" } else { "关闭窗口时入托盘：关闭" },
                        ButtonVariant::Secondary, true, move || callback(!enabled), p)
                })))
                .child(close.map(|close| ui_kit::action_button("关闭界面", ButtonVariant::Secondary, true, move || close(), p)))
                .child(dynamic(move || {
                    let logs = logs.clone();
                    crate::diagnostics::log_available(ui).then(|| {
                        let service = ui.state.with(|state| state.runtime_mode.is_service_attached());
                        ui_kit::action_button(if service { "导出脱敏日志" } else { "打开日志" },
                            ButtonVariant::Secondary, true, move || logs(), p)
                    })
                }))
                .child(quit.map(|quit| dynamic(move || {
                    let label = if ui.state.with(|state| state.runtime_mode.is_service_attached()) {
                        "退出界面（保持后台服务运行）"
                    } else {
                        "退出 MioCube"
                    };
                    let quit = quit.clone();
                    ui_kit::action_button(label, ButtonVariant::Danger, true, move || quit(), p)
                })))))
        .child(netcheck_panel(ui, netcheck_expanded))
        .child(ui_kit::card(p)
            .child(ui_kit::section_header("诊断与安全", None, p))
            .child(view().flex_row().flex_wrap().gap_2()
                .child(ui_kit::action_button("诊断与身份", ButtonVariant::Secondary, true, move || diagnostics(), p))
                .child(ui_kit::action_button("安全与退出网络", ButtonVariant::Secondary, true, move || safety(), p))))
        .into_element()
}

/// Local network check for settings, local device details and the status popover.
/// The caller owns `expanded`, so refresh does not collapse the details.
pub fn netcheck_panel(ui: Ui, expanded: Signal<bool>) -> AnyElement {
    let p = ui_kit::palette(false);
    ui_kit::card(p)
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_2()
                .child(icon_view(UiIcon::Activity, 20.0, p.accent))
                .child(text("本机网络体检")),
        )
        .child(when(
            move || ui.state.with(|state| state.network_paused),
            move || {
                ui_kit::inline_note(
                    "联网已暂停；体检仅检查本机，不进行出站探测。此前的结果可能反映暂停前的状态。",
                    Tone::Amber,
                    p,
                )
            },
        ))
        .child(dynamic(move || {
            ui.state.with(|state| match &state.netcheck {
                NetcheckState::Idle => text("尚未运行网络体检。").into_element(),
                NetcheckState::Running => text("正在运行网络体检…").into_element(),
                NetcheckState::Failed(error) => {
                    text(format!("体检失败 · {}", sanitize_diagnostic_text(error))).into_element()
                }
                NetcheckState::Ready(report) => text(report_summary(report)).into_element(),
            })
        }))
        .child(dynamic(move || {
            let (running, first) = ui.state.with(|state| {
                (
                    matches!(state.netcheck, NetcheckState::Running),
                    matches!(state.netcheck, NetcheckState::Idle),
                )
            });
            ui_kit::action_button(
                if first {
                    "运行网络体检"
                } else {
                    "重新体检"
                },
                ButtonVariant::Primary,
                !running,
                move || ui.send(node::Action::RunNetcheck),
                p,
            )
        }))
        .child(when(
            move || {
                ui.state
                    .with(|state| matches!(state.netcheck, NetcheckState::Ready(_)))
            },
            move || {
                view()
                    .gap_2()
                    .child(text(move || {
                        ui.state.with(|state| match &state.netcheck {
                            NetcheckState::Ready(report) => report_relays(report),
                            _ => String::new(),
                        })
                    }))
                    .child(
                        view()
                            .flex_row()
                            .flex_wrap()
                            .gap_2()
                            .child(dynamic(move || {
                                ui_kit::action_button(
                                    if expanded.get() {
                                        "收起详情"
                                    } else {
                                        "展开详情"
                                    },
                                    ButtonVariant::Soft,
                                    true,
                                    move || expanded.set(!expanded.get_untracked()),
                                    p,
                                )
                            }))
                            .child(ui_kit::action_button(
                                "复制脱敏详情",
                                ButtonVariant::Secondary,
                                true,
                                move || {
                                    if let NetcheckState::Ready(report) =
                                        ui.state.with_untracked(|state| state.netcheck.clone())
                                    {
                                        element::set_clipboard(report_detail(&report));
                                        ui.message.set("已复制脱敏网络体检详情。".into());
                                    }
                                },
                                p,
                            )),
                    )
                    .child(when(
                        move || expanded.get(),
                        move || {
                            text(move || {
                                ui.state.with(|state| match &state.netcheck {
                                    NetcheckState::Ready(report) => report_detail(report),
                                    _ => String::new(),
                                })
                            })
                        },
                    ))
            },
        ))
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
    let mut measured: Vec<_> = report
        .relays
        .iter()
        .filter(|r| r.reachable && r.rtt_ms.is_some())
        .collect();
    measured.sort_by_key(|r| r.rtt_ms);
    if measured.is_empty() {
        return "中继：暂无测量结果".into();
    }
    measured
        .into_iter()
        .take(3)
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
            format!(
                "{} · {} ms{}",
                name,
                relay.rtt_ms.unwrap_or_default(),
                if relay.preferred { " · 最佳" } else { "" }
            )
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

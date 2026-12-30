//! Decoupled diagnostic mount slots & Causal DAG contract shared across all platform shells.

use miocube_types::{
    NodeId,
    host_ipc::LocalApiNetcheckSummary,
    links::MemberPathKind,
    notifications::NotificationCapabilityState,
};
use nsh_base::button;
use nsh_core::{Color, prelude::*};

use crate::{
    Ui, devices_v3,
    node::{AclService, Action, NetcheckState, RuntimeMode, Snapshot, Stage},
    theme_v4::{PlatformSkin, tabular_text, with_tabular_nums},
    ui_icons::{UiIcon, icon_view},
    ui_kit::UiPalette,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CapabilityFault {
    pub fault_key: String,
    pub summary: String,
    pub action_label: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PeerHealthTone {
    Normal,
    SlowRelay,
    DegradedDirect,
    Offline,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PeerHealthBadge {
    pub label: String,
    pub tone: PeerHealthTone,
    pub clickable_diag: bool,
    pub dismissible_slow: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiagStepTone {
    Green,
    BlueInfo,
    Amber,
    Red,
    Muted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DiagActionKind {
    RunNetcheck,
    ReprobeMemberDirect(String),
    PingPeer(String),
    DismissSlowPeer(String),
    CopySummary,
    ResumeNetwork,
    StartOrReconnectService,
    EnableDataRelay,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiagStepRow {
    pub tone: DiagStepTone,
    pub title: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GlobalPeerRow {
    pub peer_id: String,
    pub peer_name: String,
    pub badge: String,
    pub tone: DiagStepTone,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PeerCheckupReport {
    pub peer_id: String,
    pub peer_name: String,
    pub tone: DiagStepTone,
    pub headline: String,
    pub body: String,
    pub steps: [DiagStepRow; 3],
    pub primary_action: (&'static str, DiagActionKind),
    pub secondary_action: Option<(&'static str, DiagActionKind)>,
    pub auto_ping_needed: bool,
    pub tech_lines: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GlobalCheckupReport {
    pub tone: DiagStepTone,
    pub headline: String,
    pub subtitle: String,
    pub steps: [DiagStepRow; 3],
    pub primary_action: (&'static str, DiagActionKind),
    pub peer_rows: Vec<GlobalPeerRow>,
    pub capability_faults: Vec<(AclService, CapabilityFault)>,
    pub lan_only_online: bool,
    pub tech_lines: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TopbarHealthSummary {
    pub tone: DiagStepTone,
    pub pill_label: String,
    pub popover_headline: String,
    pub popover_subline: String,
    pub has_blocking_fault: bool,
}

// ============================================================================
// Causal DAG Core (N0 Local Service -> N1 Physical LAN -> N2 WAN -> N3 Peer / N4 Capability)
// ============================================================================

const BANNER_NO_INTERFACE_KEY: &str = "banner:no_interface";
const BANNER_CAPTIVE_PORTAL_KEY: &str = "banner:captive_portal";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LocalServiceNode {
    Ok,
    Paused,
    Starting,
    Disconnected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LanNode {
    Ready,
    NoInterface,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WanNode {
    Ok,
    LanOnlyNoWan,
    CaptivePortal,
    UdpRestricted,
    RelayFallback,
    Checking,
    Failed,
    Unknown,
}

#[derive(Clone, Debug, Default)]
struct PeerFacts {
    connected: bool,
    selected_path: bool,
    kind: Option<MemberPathKind>,
    address_scope: Option<String>,
    relay_via: Option<NodeId>,
    rtt_ms: Option<u64>,
    lost_packets: Option<u64>,
    ping_in_flight: bool,
    last_ping_failed: bool,
}

#[derive(Clone, Debug)]
struct FleetFacts {
    ready: bool,
    connected_peers: usize,
    lan_direct_peers: usize,
    wan_or_relay_peers: usize,
    member_data_relay_available: bool,
    member_data_relay_enabled: bool,
}

impl Default for FleetFacts {
    fn default() -> Self {
        Self {
            ready: false,
            connected_peers: 0,
            lan_direct_peers: 0,
            wan_or_relay_peers: 0,
            member_data_relay_available: true,
            member_data_relay_enabled: true,
        }
    }
}

fn read_peer_facts(s: &Snapshot, peer_id: &str) -> PeerFacts {
    #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
    {
        let raw = s.links.peer_path_facts(peer_id);
        PeerFacts {
            connected: raw.connected,
            selected_path: raw.selected_path,
            kind: raw.kind,
            address_scope: raw.address_scope,
            relay_via: raw.relay_via,
            rtt_ms: raw.rtt_ms,
            lost_packets: raw.lost_packets,
            ping_in_flight: raw.ping_in_flight,
            last_ping_failed: raw.last_ping_failed,
        }
    }
    #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
    {
        let _ = (s, peer_id);
        PeerFacts::default()
    }
}

fn read_fleet_facts(s: &Snapshot) -> FleetFacts {
    #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
    {
        let raw = s.links.fleet_link_facts();
        FleetFacts {
            ready: raw.ready,
            connected_peers: raw.connected_peers,
            lan_direct_peers: raw.lan_direct_peers,
            wan_or_relay_peers: raw.wan_or_relay_peers,
            member_data_relay_available: raw.member_data_relay_available,
            member_data_relay_enabled: raw.member_data_relay_enabled,
        }
    }
    #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
    {
        let _ = s;
        FleetFacts::default()
    }
}

/// N0: Local host service liveness.
/// Note: `ServiceAttached { pipe_connected: true, agent_active: false, .. }`
/// intentionally does NOT pollute N0; desktop agent readiness belongs to N4.
fn eval_n0(s: &Snapshot) -> LocalServiceNode {
    #[cfg(all(target_arch = "wasm32", feature = "web-host"))]
    if s.web["offline"] == true {
        return LocalServiceNode::Disconnected;
    }
    if matches!(
        s.runtime_mode,
        RuntimeMode::ServiceAttached {
            pipe_connected: false,
            ..
        }
    ) {
        return LocalServiceNode::Disconnected;
    }
    if s.network_paused {
        return LocalServiceNode::Paused;
    }
    match s.stage {
        Stage::Down | Stage::Unavailable => LocalServiceNode::Disconnected,
        Stage::Starting => LocalServiceNode::Starting,
        _ => LocalServiceNode::Ok,
    }
}

/// N1 (Physical LAN) and N2 (WAN channel), strictly Fact-over-Probe.
fn eval_n1_n2(s: &Snapshot, fleet: &FleetFacts) -> (LanNode, WanNode) {
    let n1 = if fleet.connected_peers > 0 {
        LanNode::Ready
    } else if let NetcheckState::Ready(report) = &s.netcheck {
        if report.local_ipv4 == Some(false) && report.local_ipv6 == Some(false) {
            LanNode::NoInterface
        } else {
            LanNode::Ready
        }
    } else {
        LanNode::Unknown
    };

    let n2 = if fleet.wan_or_relay_peers > 0 {
        WanNode::Ok
    } else if n1 == LanNode::NoInterface {
        WanNode::LanOnlyNoWan
    } else {
        match &s.netcheck {
            NetcheckState::Ready(report) => {
                if report.captive_portal_suspected == Some(true) {
                    WanNode::CaptivePortal
                } else {
                    match report.summary_code {
                        LocalApiNetcheckSummary::Offline => {
                            if n1 == LanNode::Ready {
                                WanNode::LanOnlyNoWan
                            } else {
                                WanNode::Unknown
                            }
                        }
                        LocalApiNetcheckSummary::DirectReady => WanNode::Ok,
                        LocalApiNetcheckSummary::UdpRestricted => WanNode::UdpRestricted,
                        LocalApiNetcheckSummary::RelayOnly
                        | LocalApiNetcheckSummary::SymmetricNatRelayFallback => {
                            WanNode::RelayFallback
                        }
                    }
                }
            }
            NetcheckState::Running => WanNode::Checking,
            NetcheckState::Failed(_) => WanNode::Failed,
            NetcheckState::Idle => WanNode::Unknown,
        }
    };

    (n1, n2)
}

fn relay_manually_disabled(fleet: &FleetFacts) -> bool {
    fleet.ready && fleet.member_data_relay_available && !fleet.member_data_relay_enabled
}

fn step_n0(n0: LocalServiceNode) -> DiagStepRow {
    let (tone, detail) = match n0 {
        LocalServiceNode::Ok => (DiagStepTone::Green, "运行正常"),
        LocalServiceNode::Paused => (DiagStepTone::Amber, "同步已暂停"),
        LocalServiceNode::Starting => (DiagStepTone::BlueInfo, "正在启动服务…"),
        LocalServiceNode::Disconnected => (DiagStepTone::Red, "后台服务未运行"),
    };
    DiagStepRow {
        tone,
        title: "本机服务".into(),
        detail: detail.into(),
    }
}

fn step_n1_n2(
    n0: LocalServiceNode,
    n1: LanNode,
    n2: WanNode,
    lan_only_online: bool,
    relay_off: bool,
) -> DiagStepRow {
    let (tone, detail) = if n0 != LocalServiceNode::Ok {
        (DiagStepTone::Muted, "需先恢复本机服务")
    } else if n1 == LanNode::NoInterface {
        (DiagStepTone::Red, "未检测到 Wi-Fi 或有线网络")
    } else {
        match n2 {
            WanNode::Ok => {
                if relay_off {
                    (DiagStepTone::Amber, "外网通畅，但已手动关闭数据中转")
                } else {
                    (DiagStepTone::Green, "局域网与外网均通畅")
                }
            }
            WanNode::LanOnlyNoWan => {
                if lan_only_online {
                    (DiagStepTone::BlueInfo, "仅局域网可用（不影响内网设备）")
                } else {
                    (DiagStepTone::Amber, "未连通外网（当前仅局域网可用）")
                }
            }
            WanNode::CaptivePortal => (DiagStepTone::Amber, "当前 Wi-Fi 需网页登录认证"),
            WanNode::UdpRestricted => {
                if relay_off {
                    (DiagStepTone::Amber, "UDP 受限，且已手动关闭数据中转")
                } else {
                    (DiagStepTone::BlueInfo, "外网可用（UDP 受限，已自动中转）")
                }
            }
            WanNode::RelayFallback => {
                if relay_off {
                    (DiagStepTone::Amber, "当前网络限制直连，但已关闭数据中转")
                } else {
                    (DiagStepTone::BlueInfo, "外网可用（当前网络限制直连）")
                }
            }
            WanNode::Checking => (DiagStepTone::BlueInfo, "正在检测网络连接…"),
            WanNode::Failed => (DiagStepTone::Amber, "网络检测暂未完成"),
            WanNode::Unknown => {
                if n1 == LanNode::Ready {
                    (DiagStepTone::Green, "局域网连接正常")
                } else {
                    (DiagStepTone::Muted, "等待网络检测结果")
                }
            }
        }
    };
    DiagStepRow {
        tone,
        title: "网络连接".into(),
        detail: detail.into(),
    }
}

fn fmt_rtt_paren(rtt_ms: Option<u64>) -> String {
    rtt_ms.map(|ms| format!("（{ms}ms）")).unwrap_or_default()
}

fn netcheck_tech_lines(s: &Snapshot, fleet: &FleetFacts) -> Vec<String> {
    let mut lines = vec![s.runtime_mode.summary_line()];
    if fleet.ready {
        let relay_desc = if !fleet.member_data_relay_available {
            "不可用"
        } else if fleet.member_data_relay_enabled {
            "已开启"
        } else {
            "已手动关闭"
        };
        lines.push(format!(
            "会话统计：在线 {} 台（内网直连 {} · 外网/中转 {}）· 数据中转：{}",
            fleet.connected_peers,
            fleet.lan_direct_peers,
            fleet.wan_or_relay_peers,
            relay_desc
        ));
    }
    match &s.netcheck {
        NetcheckState::Ready(r) => {
            let code = match r.summary_code {
                LocalApiNetcheckSummary::DirectReady => "direct_ready",
                LocalApiNetcheckSummary::SymmetricNatRelayFallback => "symmetric_nat_relay",
                LocalApiNetcheckSummary::RelayOnly => "relay_only",
                LocalApiNetcheckSummary::UdpRestricted => "udp_restricted",
                LocalApiNetcheckSummary::Offline => "offline",
            };
            lines.push(format!(
                "网络体检：{code} · IPv4={:?} IPv6={:?} · UDP={} · Portal={:?}",
                r.local_ipv4, r.local_ipv6, r.udp_available, r.captive_portal_suspected
            ));
            if let Some(relay) = r.preferred_relay.as_deref() {
                lines.push(format!("首选探测中继：{relay}"));
            }
        }
        NetcheckState::Running => lines.push("网络体检：运行中".into()),
        NetcheckState::Failed(err) => {
            lines.push(format!(
                "网络体检失败：{}",
                crate::sanitize_diagnostic_text(err)
            ));
        }
        NetcheckState::Idle => lines.push("网络体检：尚未执行".into()),
    }
    lines
}

fn canonical_capability_fault_key(service: AclService) -> Option<&'static str> {
    match service {
        AclService::Files => Some("files:dir"),
        AclService::Notifications => Some("notifications:perm"),
        AclService::Clipboard => Some("clipboard:unavailable"),
        AclService::DesktopInput => Some("desktop_input:agent"),
        AclService::DesktopStream => Some("desktop_stream:host"),
        _ => None,
    }
}

// ============================================================================
// Public Slot API
// ============================================================================

pub(crate) fn render_global_fault_banner(
    ui: Ui,
    skin: PlatformSkin,
    p: UiPalette,
) -> Option<View> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum BannerKind {
        ServiceDown {
            #[cfg(windows)]
            service_attached: bool,
        },
        NoInterface,
        CaptivePortal,
        None,
    }

    let kind = ui.state.with(|s| {
        let n0 = eval_n0(s);
        let fleet = read_fleet_facts(s);
        let (n1, n2) = eval_n1_n2(s, &fleet);
        let online_count = fleet.connected_peers.max(
            s.devices
                .iter()
                .filter(|d| !d.own && devices_v3::device_connection(s, d).1)
                .count(),
        );

        if n0 == LocalServiceNode::Disconnected {
            BannerKind::ServiceDown {
                #[cfg(windows)]
                service_attached: s.runtime_mode.is_service_attached(),
            }
        } else if n0 == LocalServiceNode::Ok && n1 == LanNode::NoInterface {
            BannerKind::NoInterface
        } else if n0 == LocalServiceNode::Ok
            && n2 == WanNode::CaptivePortal
            && online_count == 0
        {
            BannerKind::CaptivePortal
        } else {
            // Pure LAN (`LanOnlyNoWan`), Paused, Starting, or Healthy NEVER render a banner.
            BannerKind::None
        }
    });

    let (is_red, title, detail, primary_label, dismiss_key): (
        bool,
        &'static str,
        &'static str,
        &'static str,
        Option<&'static str>,
    ) = match kind {
        BannerKind::None => return None,
        BannerKind::ServiceDown { .. } => (
            true,
            "后台服务未运行",
            "无法连接到 MioCube 后台服务，跨设备同步暂不可用。",
            {
                #[cfg(windows)]
                {
                    "启动服务"
                }
                #[cfg(not(windows))]
                {
                    "立即重连"
                }
            },
            None,
        ),
        BannerKind::NoInterface => {
            if ui.is_global_banner_dismissed(BANNER_NO_INTERFACE_KEY) {
                return None;
            }
            (
                true,
                "未检测到 Wi-Fi 或有线网络",
                "请连接 Wi-Fi 或网线，恢复后自动重连设备。",
                "重新检测",
                Some(BANNER_NO_INTERFACE_KEY),
            )
        }
        BannerKind::CaptivePortal => {
            if ui.is_global_banner_dismissed(BANNER_CAPTIVE_PORTAL_KEY) {
                return None;
            }
            (
                false,
                "当前 Wi-Fi 需要网页登录认证",
                "请先在浏览器完成认证登录，再点击重新检测。",
                "重新检测",
                Some(BANNER_CAPTIVE_PORTAL_KEY),
            )
        }
    };

    let (bg, border, ink, btn_bg, btn_fg) = if is_red {
        (p.red_soft, p.red_border, p.red_ink, p.red, p.on_red)
    } else {
        (
            p.amber_soft,
            p.amber_border,
            p.amber_ink,
            p.bg_elevated,
            p.amber_ink,
        )
    };

    let (radius, btn_radius, btn_h, btn_px, close_size) = match skin {
        PlatformSkin::FluentWin11 => (6.0, 4.0, 32.0, 12.0, 32.0),
        PlatformSkin::AppleDesktop => (14.0, 8.0, 28.0, 10.0, 28.0),
        PlatformSkin::Material3Android => (20.0, 999.0, 48.0, 16.0, 48.0),
    };

    let mut action_btn = button()
        .accessibility_label(Some(SharedString::from(primary_label)))
        .flex_shrink_0()
        .h(px(btn_h))
        .px(px(btn_px))
        .rounded(px(btn_radius))
        .bg(btn_bg)
        .items_center()
        .justify_center()
        .active(|s| s.opacity(0.84))
        .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
        .on_press(move || match kind {
            BannerKind::ServiceDown {
                #[cfg(windows)]
                service_attached,
            } => {
                #[cfg(windows)]
                if service_attached {
                    ui.send(Action::ControlBackgroundService(true));
                } else {
                    ui.send(Action::Retry);
                }
                #[cfg(not(windows))]
                ui.send(Action::Retry);
            }
            BannerKind::NoInterface | BannerKind::CaptivePortal => {
                ui.send(Action::RunNetcheck);
            }
            BannerKind::None => {}
        })
        .child(
            with_tabular_nums(text(primary_label))
                .text_size(px(12.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(btn_fg),
        );
    if !is_red {
        action_btn = action_btn.border_1().border_color(p.amber_border);
    }

    let mut controls = view()
        .flex_row()
        .flex_shrink_0()
        .items_center()
        .gap(px(6.0))
        .child(action_btn);

    if let Some(key) = dismiss_key {
        controls = controls.child(
            button()
                .accessibility_label(Some(SharedString::from("关闭此提示")))
                .size(px(close_size))
                .flex_shrink_0()
                .rounded(px(btn_radius))
                .bg(Color::TRANSPARENT)
                .hover(move |s| s.bg(if is_red { p.red_border } else { p.amber_border }))
                .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                .items_center()
                .justify_center()
                .on_press(move || ui.dismiss_global_banner(key.to_owned()))
                .child(icon_view(
                    UiIcon::Close,
                    if skin == PlatformSkin::Material3Android {
                        16.0
                    } else {
                        13.0
                    },
                    ink,
                )),
        );
    }

    let mut banner = view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .px(px(14.0))
        .py(px(if skin == PlatformSkin::Material3Android {
            10.0
        } else {
            9.0
        }))
        .rounded(px(radius))
        .bg(bg)
        .border_1()
        .border_color(border)
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(9.0))
                .flex_1()
                .min_w(px(180.0))
                .child(icon_view(UiIcon::Warning, 16.0, ink))
                .child(
                    view()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.0))
                        .gap(px(1.0))
                        .child(
                            tabular_text(title)
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(ink)
                                .truncate(),
                        )
                        .child(
                            tabular_text(detail)
                                .text_size(px(11.5))
                                .text_color(ink)
                                .truncate(),
                        ),
                ),
        )
        .child(controls);

    match skin {
        PlatformSkin::FluentWin11 => {
            banner = banner.mx(px(16.0)).mt(px(10.0));
        }
        PlatformSkin::Material3Android => {
            banner = banner.mx(px(16.0)).mt(px(6.0)).mb(px(4.0));
        }
        PlatformSkin::AppleDesktop => {}
    }

    Some(banner)
}

fn raw_capability_fault_in(
    s: &Snapshot,
    enabled: bool,
    service: AclService,
) -> Option<CapabilityFault> {
    let key = canonical_capability_fault_key(service)?;
    let n0 = eval_n0(s);
    if n0 != LocalServiceNode::Ok {
        return None;
    }
    if !enabled && service != AclService::Files {
        return None;
    }

    let agent_offline = matches!(
        s.runtime_mode,
        RuntimeMode::ServiceAttached {
            pipe_connected: true,
            agent_active: false,
            ..
        }
    );

    match service {
        AclService::Files => {
            #[cfg(any(
                test,
                all(
                    not(target_os = "android"),
                    not(target_arch = "wasm32"),
                    any(windows, not(feature = "host-runtime"))
                )
            ))]
            let has_folder_err = enabled && s.files.receive_folder_error().is_some();
            #[cfg(not(any(
                test,
                all(
                    not(target_os = "android"),
                    not(target_arch = "wasm32"),
                    any(windows, not(feature = "host-runtime"))
                )
            )))]
            let has_folder_err = false;

            #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
            let recent_transfer_err = s
                .files
                .diagnostic()
                .error
                .map(|err| crate::sanitize_diagnostic_text(&err.text));
            #[cfg(not(any(
                windows,
                target_os = "android",
                test,
                not(feature = "host-runtime")
            )))]
            let recent_transfer_err: Option<String> = None;

            if has_folder_err {
                Some(CapabilityFault {
                    fault_key: key.to_owned(),
                    summary: "保存目录无法写入".into(),
                    action_label: "去修改",
                })
            } else {
                recent_transfer_err.map(|msg| CapabilityFault {
                    fault_key: key.to_owned(),
                    summary: msg,
                    action_label: "查看",
                })
            }
        }
        AclService::Notifications => {
            use NotificationCapabilityState as Cap;
            let perm_missing = matches!(
                s.notifications.capture,
                Cap::PermissionRequired | Cap::Denied
            ) || matches!(
                s.notifications.receive,
                Cap::PermissionRequired | Cap::Denied
            ) || matches!(
                s.notifications.popup,
                Cap::PermissionRequired | Cap::Denied
            );
            perm_missing.then(|| CapabilityFault {
                fault_key: key.to_owned(),
                summary: "通知权限未开启".into(),
                action_label: "去开启",
            })
        }
        AclService::Clipboard => {
            let broken = s.clipboard.as_ref().is_none_or(|c| {
                let unavailable = !matches!(c.overview(false).as_str(), "已开启" | "已关闭");
                let has_last_error = c.diagnostic().error.is_some();
                unavailable || has_last_error
            });
            broken.then(|| CapabilityFault {
                fault_key: key.to_owned(),
                summary: "剪贴板暂不可用".into(),
                action_label: "查看",
            })
        }
        AclService::DesktopInput => {
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            let input_not_ready = {
                let st = s.desktop_input.status();
                st.capable && !st.available
            };
            #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
            let input_not_ready = false;

            (agent_offline || input_not_ready).then(|| CapabilityFault {
                fault_key: key.to_owned(),
                summary: "桌面控制未就绪".into(),
                action_label: "查看",
            })
        }
        AclService::DesktopStream => {
            #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
            let stream_not_ready = {
                use miocube_types::desktop_stream::StreamIssue;
                let host_not_ready = !s.desktop_stream.host_ready_state();
                let severe_issue = matches!(
                    s.desktop_stream.playback().last_issue,
                    Some(StreamIssue::Hardware | StreamIssue::Denied | StreamIssue::HostFailed)
                ) || s.desktop_stream.diagnostic().error.as_ref().is_some_and(|e| {
                    e.text.contains("硬件路径不可用")
                        || e.text.contains("未获授权")
                        || e.text.contains("采集或远控失败")
                });
                host_not_ready && severe_issue
            };
            #[cfg(not(any(
                windows,
                target_os = "android",
                test,
                not(feature = "host-runtime")
            )))]
            let stream_not_ready = false;

            (agent_offline || stream_not_ready).then(|| CapabilityFault {
                fault_key: key.to_owned(),
                summary: "画面采集未就绪".into(),
                action_label: "查看",
            })
        }
        _ => None,
    }
}

fn peer_slow_recovered_in(s: &Snapshot, peer_id: &str) -> bool {
    if eval_n0(s) != LocalServiceNode::Ok {
        return false;
    }
    let Some(dev) = s.devices.iter().find(|d| d.id == peer_id) else {
        return false;
    };
    let facts = read_peer_facts(s, peer_id);
    let (_, fallback_online, _) = devices_v3::device_connection(s, dev);
    if !(facts.connected || fallback_online) {
        return false;
    }
    let scope = facts.address_scope.as_deref();
    match (facts.kind, facts.rtt_ms) {
        (Some(MemberPathKind::Direct), Some(rtt)) => scope != Some("overlay") && rtt < 100,
        (Some(MemberPathKind::Relay), Some(rtt)) => rtt < 60,
        _ => false,
    }
}

/// Auto-reconcile recovered banner / capability-fault / slow-peer dismissals on snapshot
/// arrival (`Ui::apply_snapshot`), keeping render/read slots 100% pure with zero synchronous
/// preference writes during UI rendering.
pub(crate) fn reconcile_dismissals(ui: Ui) {
    let notif_suspended = ui.notifications.suspended.get_untracked();
    let dismissed_banners = ui.dismissed_global_banners.get_untracked();
    let dismissed_caps = ui.dismissed_capability_faults.get_untracked();
    let dismissed_peers = ui.dismissed_slow_peers.get_untracked();
    if dismissed_banners.is_empty() && dismissed_caps.is_empty() && dismissed_peers.is_empty() {
        return;
    }

    let (clear_banners, clear_caps, clear_peers) = ui.state.with_untracked(|s| {
        if eval_n0(s) != LocalServiceNode::Ok {
            return (Vec::new(), Vec::new(), Vec::new());
        }

        let mut banners = Vec::new();
        if !dismissed_banners.is_empty() {
            let fleet = read_fleet_facts(s);
            let (n1, n2) = eval_n1_n2(s, &fleet);
            if n1 != LanNode::NoInterface && dismissed_banners.contains(BANNER_NO_INTERFACE_KEY) {
                banners.push(BANNER_NO_INTERFACE_KEY);
            }
            if n2 != WanNode::CaptivePortal && dismissed_banners.contains(BANNER_CAPTIVE_PORTAL_KEY)
            {
                banners.push(BANNER_CAPTIVE_PORTAL_KEY);
            }
        }

        let mut caps = Vec::new();
        if !dismissed_caps.is_empty() {
            const SERVICES: [AclService; 5] = [
                AclService::Files,
                AclService::Notifications,
                AclService::Clipboard,
                AclService::DesktopInput,
                AclService::DesktopStream,
            ];
            for service in SERVICES {
                let Some(key) = canonical_capability_fault_key(service) else {
                    continue;
                };
                if !dismissed_caps.contains(key) {
                    continue;
                }
                let enabled = crate::daily_service_enabled_in(s, notif_suspended, service);
                if raw_capability_fault_in(s, enabled, service).is_none() {
                    caps.push(key);
                }
            }
        }

        let mut peers = Vec::new();
        for peer_id in &dismissed_peers {
            if peer_slow_recovered_in(s, peer_id) {
                peers.push(peer_id.clone());
            }
        }

        (banners, caps, peers)
    });

    for key in clear_banners {
        ui.clear_global_banner_dismissal(key);
    }
    for key in clear_caps {
        ui.clear_capability_fault_dismissal(key);
    }
    for peer_id in clear_peers {
        ui.clear_slow_peer_dismissal(&peer_id);
    }
}

pub(crate) fn capability_fault_hint(ui: Ui, service: AclService) -> Option<CapabilityFault> {
    let _ = canonical_capability_fault_key(service)?;
    let enabled = ui.daily_service_enabled(service);
    let fault = ui
        .state
        .with(|s| raw_capability_fault_in(s, enabled, service))?;
    if ui.is_capability_fault_dismissed(&fault.fault_key) {
        None
    } else {
        Some(fault)
    }
}

pub(crate) fn peer_health_badge(ui: Ui, peer_id: &str) -> PeerHealthBadge {
    let dismissed = ui.is_slow_peer_dismissed(peer_id);
    ui.state.with(|s| {
        match eval_n0(s) {
            LocalServiceNode::Paused => {
                return PeerHealthBadge {
                    label: "同步已暂停".into(),
                    tone: PeerHealthTone::Offline,
                    clickable_diag: true,
                    dismissible_slow: false,
                };
            }
            LocalServiceNode::Disconnected => {
                return PeerHealthBadge {
                    label: "服务未运行".into(),
                    tone: PeerHealthTone::Offline,
                    clickable_diag: true,
                    dismissible_slow: false,
                };
            }
            LocalServiceNode::Starting => {
                return PeerHealthBadge {
                    label: "正在启动…".into(),
                    tone: PeerHealthTone::Offline,
                    clickable_diag: true,
                    dismissible_slow: false,
                };
            }
            LocalServiceNode::Ok => {}
        }

        let Some(dev) = s.devices.iter().find(|d| d.id == peer_id) else {
            return PeerHealthBadge {
                label: "离线".into(),
                tone: PeerHealthTone::Offline,
                clickable_diag: true,
                dismissible_slow: false,
            };
        };

        let facts = read_peer_facts(s, peer_id);
        let (fallback_label, fallback_online, _) = devices_v3::device_connection(s, dev);
        let connected = facts.connected || fallback_online;
        if !connected {
            return PeerHealthBadge {
                label: "离线".into(),
                tone: PeerHealthTone::Offline,
                clickable_diag: true,
                dismissible_slow: false,
            };
        }

        let scope = facts.address_scope.as_deref();
        match facts.kind {
            Some(MemberPathKind::Direct) => {
                let is_lan = scope == Some("private-lan");
                let is_overlay = scope == Some("overlay");
                if is_overlay && let Some(rtt) = facts.rtt_ms.filter(|&ms| ms >= 80) {
                    if !dismissed {
                        PeerHealthBadge {
                            label: format!("经 VPN · {rtt}ms"),
                            tone: PeerHealthTone::DegradedDirect,
                            clickable_diag: true,
                            dismissible_slow: true,
                        }
                    } else {
                        PeerHealthBadge {
                            label: format!("直连 {rtt}ms"),
                            tone: PeerHealthTone::Normal,
                            clickable_diag: true,
                            dismissible_slow: false,
                        }
                    }
                } else if let Some(rtt) = facts.rtt_ms.filter(|&ms| ms >= 150) {
                    if !dismissed {
                        PeerHealthBadge {
                            label: format!("直连波动 · {rtt}ms"),
                            tone: PeerHealthTone::DegradedDirect,
                            clickable_diag: true,
                            dismissible_slow: true,
                        }
                    } else {
                        PeerHealthBadge {
                            label: format!("直连 {rtt}ms"),
                            tone: PeerHealthTone::Normal,
                            clickable_diag: true,
                            dismissible_slow: false,
                        }
                    }
                } else {
                    let label = match (is_lan, facts.rtt_ms) {
                        (true, Some(rtt)) => format!("局域网直连 · {rtt}ms"),
                        (true, None) => "局域网直连".into(),
                        (false, Some(rtt)) => format!("直连 · {rtt}ms"),
                        (false, None) => "已直连".into(),
                    };
                    PeerHealthBadge {
                        label,
                        tone: PeerHealthTone::Normal,
                        clickable_diag: false,
                        dismissible_slow: false,
                    }
                }
            }
            Some(MemberPathKind::Relay) => {
                if let Some(rtt) = facts.rtt_ms.filter(|&ms| ms >= 80) {
                    if !dismissed {
                        PeerHealthBadge {
                            label: format!("中转偏慢 · {rtt}ms"),
                            tone: PeerHealthTone::SlowRelay,
                            clickable_diag: true,
                            dismissible_slow: true,
                        }
                    } else {
                        PeerHealthBadge {
                            label: format!("中转 {rtt}ms"),
                            tone: PeerHealthTone::Normal,
                            clickable_diag: true,
                            dismissible_slow: false,
                        }
                    }
                } else {
                    let label = match facts.rtt_ms {
                        Some(rtt) => format!("中转 {rtt}ms"),
                        None => "中转连接".into(),
                    };
                    PeerHealthBadge {
                        label,
                        tone: PeerHealthTone::Normal,
                        clickable_diag: true,
                        dismissible_slow: false,
                    }
                }
            }
            None => {
                let is_relay =
                    fallback_label.contains("中继") || fallback_label.contains("中转");
                if is_relay {
                    let slow = !dismissed;
                    PeerHealthBadge {
                        label: fallback_label,
                        tone: if slow {
                            PeerHealthTone::SlowRelay
                        } else {
                            PeerHealthTone::Normal
                        },
                        clickable_diag: true,
                        dismissible_slow: slow,
                    }
                } else {
                    PeerHealthBadge {
                        label: fallback_label,
                        tone: PeerHealthTone::Normal,
                        clickable_diag: false,
                        dismissible_slow: false,
                    }
                }
            }
        }
    })
}

pub(crate) fn evaluate_topbar_health(ui: Ui) -> TopbarHealthSummary {
    let (n0, n1, n2, total_remote, online_count, remote_ids, relay_off) = ui.state.with(|s| {
        let n0 = eval_n0(s);
        let fleet = read_fleet_facts(s);
        let (n1, n2) = eval_n1_n2(s, &fleet);
        let remote_ids: Vec<String> = s
            .devices
            .iter()
            .filter(|d| !d.own)
            .map(|d| d.id.clone())
            .collect();
        let online_devices = s
            .devices
            .iter()
            .filter(|d| {
                !d.own
                    && (read_peer_facts(s, &d.id).connected
                        || devices_v3::device_connection(s, d).1)
            })
            .count();
        let online_count = online_devices.max(fleet.connected_peers);
        (
            n0,
            n1,
            n2,
            remote_ids.len(),
            online_count,
            remote_ids,
            relay_manually_disabled(&fleet),
        )
    });

    match n0 {
        LocalServiceNode::Disconnected => {
            return TopbarHealthSummary {
                tone: DiagStepTone::Red,
                pill_label: "后台服务未运行".into(),
                popover_headline: "后台服务未运行".into(),
                popover_subline: "点击启动或重连后台服务".into(),
                has_blocking_fault: true,
            };
        }
        LocalServiceNode::Paused => {
            return TopbarHealthSummary {
                tone: DiagStepTone::Amber,
                pill_label: "同步已暂停".into(),
                popover_headline: "已暂停同步".into(),
                popover_subline: "恢复同步后自动重连设备".into(),
                has_blocking_fault: false,
            };
        }
        LocalServiceNode::Starting => {
            return TopbarHealthSummary {
                tone: DiagStepTone::BlueInfo,
                pill_label: "正在启动…".into(),
                popover_headline: "正在启动服务…".into(),
                popover_subline: "节点初始化完成后自动联机".into(),
                has_blocking_fault: false,
            };
        }
        LocalServiceNode::Ok => {}
    }

    if n1 == LanNode::NoInterface {
        return TopbarHealthSummary {
            tone: DiagStepTone::Red,
            pill_label: "未连接网络".into(),
            popover_headline: "未检测到 Wi-Fi 或有线网络".into(),
            popover_subline: "请先连接 Wi-Fi 或有线网络".into(),
            has_blocking_fault: true,
        };
    }

    if n2 == WanNode::CaptivePortal && online_count == 0 {
        return TopbarHealthSummary {
            tone: DiagStepTone::Amber,
            pill_label: "需网络认证".into(),
            popover_headline: "当前 Wi-Fi 需网页登录认证".into(),
            popover_subline: "认证完成后点击重新检测".into(),
            has_blocking_fault: true,
        };
    }

    if n2 == WanNode::LanOnlyNoWan {
        if online_count > 0 {
            return TopbarHealthSummary {
                tone: DiagStepTone::Green,
                pill_label: format!("{online_count} 台在线"),
                popover_headline: "局域网连接正常".into(),
                popover_subline: "仅局域网可用（不影响内网设备）".into(),
                has_blocking_fault: false,
            };
        }
        return TopbarHealthSummary {
            tone: DiagStepTone::Amber,
            pill_label: "仅局域网".into(),
            popover_headline: "当前仅局域网可用".into(),
            popover_subline: "未连通外网，仅可连同一局域网设备".into(),
            has_blocking_fault: false,
        };
    }

    let slow_count = remote_ids
        .iter()
        .filter(|id| {
            matches!(
                peer_health_badge(ui, id).tone,
                PeerHealthTone::SlowRelay | PeerHealthTone::DegradedDirect
            )
        })
        .count();

    if relay_off
        && (online_count < total_remote
            || matches!(n2, WanNode::RelayFallback | WanNode::UdpRestricted))
    {
        return TopbarHealthSummary {
            tone: DiagStepTone::Amber,
            pill_label: if online_count > 0 {
                format!("{online_count} 台在线 · 中转已关")
            } else {
                "中转已关闭".into()
            },
            popover_headline: "数据中转已手动关闭".into(),
            popover_subline: "受限网络下可能影响跨网连接".into(),
            has_blocking_fault: false,
        };
    }

    if online_count > 0 {
        if slow_count > 0 {
            TopbarHealthSummary {
                tone: DiagStepTone::Amber,
                pill_label: format!("{online_count} 台在线 · 偏慢"),
                popover_headline: format!("{slow_count} 台设备连接偏慢"),
                popover_subline: "点击连接体检查看详情".into(),
                has_blocking_fault: false,
            }
        } else {
            TopbarHealthSummary {
                tone: DiagStepTone::Green,
                pill_label: format!("{online_count} 台在线"),
                popover_headline: "连接状态良好".into(),
                popover_subline: format!("已连接 {online_count} 台设备"),
                has_blocking_fault: false,
            }
        }
    } else if total_remote == 0 {
        TopbarHealthSummary {
            tone: DiagStepTone::Green,
            pill_label: "已就绪".into(),
            popover_headline: "本机网络正常".into(),
            popover_subline: "尚未添加其他设备".into(),
            has_blocking_fault: false,
        }
    } else {
        TopbarHealthSummary {
            tone: DiagStepTone::Green,
            pill_label: "0 台在线".into(),
            popover_headline: "本机网络正常".into(),
            popover_subline: "当前无其他在线设备".into(),
            has_blocking_fault: false,
        }
    }
}

pub(crate) fn evaluate_global_checkup(ui: Ui) -> GlobalCheckupReport {
    let (n0, n1, n2, fleet, remote_peers, tech_lines) = ui.state.with(|s| {
        let n0 = eval_n0(s);
        let fleet = read_fleet_facts(s);
        let (n1, n2) = eval_n1_n2(s, &fleet);
        let remote_peers: Vec<(String, String, bool)> = s
            .devices
            .iter()
            .filter(|d| !d.own)
            .map(|d| {
                let connected =
                    read_peer_facts(s, &d.id).connected || devices_v3::device_connection(s, d).1;
                (d.id.clone(), crate::peer_label(&s.devices, &d.id), connected)
            })
            .collect();
        let tech_lines = netcheck_tech_lines(s, &fleet);
        (n0, n1, n2, fleet, remote_peers, tech_lines)
    });

    let mut peer_rows = Vec::with_capacity(remote_peers.len());
    let mut online_count = 0usize;
    let mut slow_count = 0usize;
    for (id, name, connected) in &remote_peers {
        if *connected {
            online_count += 1;
        }
        let b = peer_health_badge(ui, id);
        let tone = match b.tone {
            PeerHealthTone::Normal => DiagStepTone::Green,
            PeerHealthTone::SlowRelay | PeerHealthTone::DegradedDirect => {
                slow_count += 1;
                DiagStepTone::Amber
            }
            PeerHealthTone::Offline => DiagStepTone::Muted,
        };
        peer_rows.push(GlobalPeerRow {
            peer_id: id.clone(),
            peer_name: name.clone(),
            badge: b.label,
            tone,
        });
    }
    online_count = online_count.max(fleet.connected_peers);
    let total_remote = peer_rows.len();

    let mut capability_faults = Vec::new();
    for &svc in crate::daily_cards_for_platform() {
        if let Some(fault) = capability_fault_hint(ui, svc) {
            capability_faults.push((svc, fault));
        }
    }

    let relay_off = relay_manually_disabled(&fleet);
    let lan_only_online = n0 == LocalServiceNode::Ok
        && n1 == LanNode::Ready
        && n2 == WanNode::LanOnlyNoWan
        && online_count > 0;

    let step0 = step_n0(n0);
    let step1 = step_n1_n2(n0, n1, n2, lan_only_online, relay_off);

    let (tone, headline, subtitle, step2, primary_action) = match n0 {
        LocalServiceNode::Disconnected => (
            DiagStepTone::Red,
            "后台服务未运行".to_owned(),
            "当前无法连接其他设备，请先启动或重连后台服务。".to_owned(),
            DiagStepRow {
                tone: DiagStepTone::Muted,
                title: "已连设备".into(),
                detail: "等待服务就绪".into(),
            },
            ("启动/重连服务", DiagActionKind::StartOrReconnectService),
        ),
        LocalServiceNode::Paused => (
            DiagStepTone::Amber,
            "已暂停同步".to_owned(),
            "跨设备连接与同步已暂停，恢复同步后将自动重连。".to_owned(),
            DiagStepRow {
                tone: DiagStepTone::Muted,
                title: "已连设备".into(),
                detail: "已暂停连接".into(),
            },
            ("恢复同步", DiagActionKind::ResumeNetwork),
        ),
        LocalServiceNode::Starting => (
            DiagStepTone::BlueInfo,
            "正在启动服务…".to_owned(),
            "后台节点正在初始化，请稍候。".to_owned(),
            DiagStepRow {
                tone: DiagStepTone::Muted,
                title: "已连设备".into(),
                detail: "等待服务就绪".into(),
            },
            ("重新检测", DiagActionKind::RunNetcheck),
        ),
        LocalServiceNode::Ok => {
            if n1 == LanNode::NoInterface {
                (
                    DiagStepTone::Red,
                    "未检测到 Wi-Fi 或有线网络".to_owned(),
                    "本机当前没有可用网络连接，请连接 Wi-Fi 或网线后重试。".to_owned(),
                    DiagStepRow {
                        tone: DiagStepTone::Muted,
                        title: "已连设备".into(),
                        detail: format!("0 / {total_remote} 台在线"),
                    },
                    ("重新检测", DiagActionKind::RunNetcheck),
                )
            } else if n2 == WanNode::CaptivePortal && online_count == 0 {
                (
                    DiagStepTone::Amber,
                    "当前 Wi-Fi 需要网页登录认证".to_owned(),
                    "请先在浏览器完成登录认证，随后点击重新检测。".to_owned(),
                    DiagStepRow {
                        tone: DiagStepTone::Muted,
                        title: "已连设备".into(),
                        detail: format!("0 / {total_remote} 台在线"),
                    },
                    ("重新检测", DiagActionKind::RunNetcheck),
                )
            } else if n2 == WanNode::LanOnlyNoWan {
                if lan_only_online {
                    (
                        DiagStepTone::Green,
                        "局域网连接正常".to_owned(),
                        format!("已直连 {online_count} 台局域网设备，无需外网即可满速使用。"),
                        DiagStepRow {
                            tone: DiagStepTone::Green,
                            title: "已连设备".into(),
                            detail: format!("{online_count} / {total_remote} 台在线"),
                        },
                        ("重新检测", DiagActionKind::RunNetcheck),
                    )
                } else {
                    (
                        DiagStepTone::Amber,
                        "当前仅局域网可用".to_owned(),
                        "当前未连通外网，仅可连接同一局域网内的设备。".to_owned(),
                        DiagStepRow {
                            tone: DiagStepTone::Muted,
                            title: "已连设备".into(),
                            detail: format!("0 / {total_remote} 台在线"),
                        },
                        ("重新检测", DiagActionKind::RunNetcheck),
                    )
                }
            } else if relay_off
                && (online_count < total_remote
                    || matches!(n2, WanNode::RelayFallback | WanNode::UdpRestricted))
            {
                (
                    DiagStepTone::Amber,
                    "数据中转已手动关闭".to_owned(),
                    "受限网络或跨网环境下需要数据中转协助连接，建议重新开启。".to_owned(),
                    DiagStepRow {
                        tone: if online_count > 0 {
                            DiagStepTone::Green
                        } else {
                            DiagStepTone::Amber
                        },
                        title: "已连设备".into(),
                        detail: format!("{online_count} / {total_remote} 台在线"),
                    },
                    ("开启数据中转", DiagActionKind::EnableDataRelay),
                )
            } else if slow_count > 0 {
                (
                    DiagStepTone::Amber,
                    format!("{slow_count} 台设备连接偏慢"),
                    "发文件与剪贴板正常；看远程桌面可能延迟较高，可点下方设备查看详情。".to_owned(),
                    DiagStepRow {
                        tone: DiagStepTone::Amber,
                        title: "已连设备".into(),
                        detail: format!("{online_count} / {total_remote} 台在线 · {slow_count} 台偏慢"),
                    },
                    ("重新检测", DiagActionKind::RunNetcheck),
                )
            } else if !capability_faults.is_empty() {
                (
                    DiagStepTone::Amber,
                    format!("{} 项本机能力需处理", capability_faults.len()),
                    "网络连接正常，但部分已开启的本机协作能力当前未就绪。".to_owned(),
                    DiagStepRow {
                        tone: if online_count > 0 {
                            DiagStepTone::Green
                        } else {
                            DiagStepTone::Muted
                        },
                        title: "已连设备".into(),
                        detail: if total_remote == 0 {
                            "尚未添加其他设备".into()
                        } else {
                            format!("{online_count} / {total_remote} 台在线")
                        },
                    },
                    ("重新检测", DiagActionKind::RunNetcheck),
                )
            } else {
                let (head, sub, s2_tone, s2_detail) = if total_remote == 0 {
                    (
                        "本机网络正常".to_owned(),
                        "尚未添加其他设备，添加后即可开始跨设备协作。".to_owned(),
                        DiagStepTone::Muted,
                        "尚未添加其他设备".into(),
                    )
                } else if online_count > 0 {
                    (
                        "连接状态良好".to_owned(),
                        format!("已连接 {online_count} / {total_remote} 台设备，协作顺畅。"),
                        DiagStepTone::Green,
                        format!("{online_count} / {total_remote} 台在线"),
                    )
                } else {
                    (
                        "本机网络正常".to_owned(),
                        "本机服务与网络均正常，当前暂无其他在线设备。".to_owned(),
                        DiagStepTone::Muted,
                        format!("0 / {total_remote} 台在线"),
                    )
                };
                (
                    DiagStepTone::Green,
                    head,
                    sub,
                    DiagStepRow {
                        tone: s2_tone,
                        title: "已连设备".into(),
                        detail: s2_detail,
                    },
                    ("重新检测", DiagActionKind::RunNetcheck),
                )
            }
        }
    };

    GlobalCheckupReport {
        tone,
        headline,
        subtitle,
        steps: [step0, step1, step2],
        primary_action,
        peer_rows,
        capability_faults,
        lan_only_online,
        tech_lines,
    }
}

pub(crate) fn evaluate_peer_checkup(ui: Ui, peer_id: &str) -> PeerCheckupReport {
    let dismissed = ui.is_slow_peer_dismissed(peer_id);

    ui.state.with(|s| {
        let peer_name = crate::peer_label(&s.devices, peer_id);
        let n0 = eval_n0(s);
        let fleet = read_fleet_facts(s);
        let (n1, n2) = eval_n1_n2(s, &fleet);
        let facts = read_peer_facts(s, peer_id);
        let fallback_online = s
            .devices
            .iter()
            .find(|d| d.id == peer_id)
            .is_some_and(|d| devices_v3::device_connection(s, d).1);
        let connected = n0 == LocalServiceNode::Ok && (facts.connected || fallback_online);
        let relay_off = relay_manually_disabled(&fleet);
        let lan_only_online = n0 == LocalServiceNode::Ok
            && n1 == LanNode::Ready
            && n2 == WanNode::LanOnlyNoWan
            && (connected || fleet.connected_peers > 0);

        let mut tech_lines = netcheck_tech_lines(s, &fleet);
        let kind_str = match facts.kind {
            Some(MemberPathKind::Direct) => "direct",
            Some(MemberPathKind::Relay) => "relay",
            None => "none",
        };
        let scope_str = facts.address_scope.as_deref().unwrap_or("-");
        let rtt_str = facts
            .rtt_ms
            .map(|ms| format!("{ms}ms"))
            .unwrap_or_else(|| "-".into());
        let loss_str = facts
            .lost_packets
            .map(|n| n.to_string())
            .unwrap_or_else(|| "-".into());
        let via_str = facts
            .relay_via
            .map(|via| {
                format!(
                    " · relay_via={}",
                    crate::peer_label(&s.devices, &via.to_string())
                )
            })
            .unwrap_or_default();
        tech_lines.push(format!(
            "对端路径：connected={} selected={} kind={} scope={} rtt={} loss={} ping_in_flight={} last_ping_failed={}{}",
            facts.connected,
            facts.selected_path,
            kind_str,
            scope_str,
            rtt_str,
            loss_str,
            facts.ping_in_flight,
            facts.last_ping_failed,
            via_str
        ));

        let step0 = step_n0(n0);
        let step1 = step_n1_n2(n0, n1, n2, lan_only_online, relay_off);

        // Fact-first: if connected, evaluate strictly from live path facts.
        if connected {
            let scope = facts.address_scope.as_deref();
            let rtt_paren = fmt_rtt_paren(facts.rtt_ms);

            let (tone, headline, body, step2, primary_action, secondary_action) = match facts.kind {
                Some(MemberPathKind::Direct) if scope == Some("private-lan") => (
                    DiagStepTone::Green,
                    format!("与 {peer_name} 局域网直连正常{rtt_paren}"),
                    "内网高速直连，无需外网即可满速使用。".to_owned(),
                    DiagStepRow {
                        tone: DiagStepTone::Green,
                        title: "连接路径".into(),
                        detail: format!("局域网直连{rtt_paren}"),
                    },
                    ("重新检测", DiagActionKind::RunNetcheck),
                    Some(("复制排障摘要", DiagActionKind::CopySummary)),
                ),
                Some(MemberPathKind::Direct)
                    if scope == Some("overlay")
                        && facts.rtt_ms.is_some_and(|ms| ms >= 80) =>
                {
                    let rtt = facts.rtt_ms.unwrap();
                    (
                        DiagStepTone::Amber,
                        format!("与 {peer_name} 经第三方 VPN 转发（{rtt}ms）"),
                        "关闭 VPN 后可恢复直接连接提速。".to_owned(),
                        DiagStepRow {
                            tone: DiagStepTone::Amber,
                            title: "连接路径".into(),
                            detail: format!("经第三方 VPN 转发（{rtt}ms）"),
                        },
                        ("重新检测", DiagActionKind::RunNetcheck),
                        (!dismissed).then(|| {
                            ("不再提醒", DiagActionKind::DismissSlowPeer(peer_id.to_owned()))
                        }),
                    )
                }
                Some(MemberPathKind::Direct) if facts.rtt_ms.is_some_and(|ms| ms >= 150) => {
                    let rtt = facts.rtt_ms.unwrap();
                    (
                        DiagStepTone::Amber,
                        format!("与 {peer_name} 已直连，但网络有波动（{rtt}ms）"),
                        "多见于 Wi-Fi 信号弱或网络高峰拥堵。".to_owned(),
                        DiagStepRow {
                            tone: DiagStepTone::Amber,
                            title: "连接路径".into(),
                            detail: format!("直连但延迟偏高（{rtt}ms）"),
                        },
                        ("重新检测", DiagActionKind::RunNetcheck),
                        (!dismissed).then(|| {
                            ("不再提醒", DiagActionKind::DismissSlowPeer(peer_id.to_owned()))
                        }),
                    )
                }
                Some(MemberPathKind::Direct) => (
                    DiagStepTone::Green,
                    format!("与 {peer_name} 已直连{rtt_paren}"),
                    "所有协作与远程桌面均满速可用。".to_owned(),
                    DiagStepRow {
                        tone: DiagStepTone::Green,
                        title: "连接路径".into(),
                        detail: format!("直接连接{rtt_paren}"),
                    },
                    ("重新检测", DiagActionKind::RunNetcheck),
                    Some(("复制排障摘要", DiagActionKind::CopySummary)),
                ),
                Some(MemberPathKind::Relay) if facts.rtt_ms.is_some_and(|ms| ms >= 80) => {
                    let rtt = facts.rtt_ms.unwrap();
                    (
                        DiagStepTone::Amber,
                        format!("已通过中转连接 {peer_name}（{rtt}ms）"),
                        "发文件、剪贴板正常；看桌面可能延迟或降画质。若两机就在身边请连同一 Wi-Fi 或关 VPN；异地办公网属正常限制，直接用即可。".to_owned(),
                        DiagStepRow {
                            tone: DiagStepTone::Amber,
                            title: "连接路径".into(),
                            detail: format!("经中转转发（{rtt}ms）"),
                        },
                        (
                            "重新尝试直连",
                            DiagActionKind::ReprobeMemberDirect(peer_id.to_owned()),
                        ),
                        (!dismissed).then(|| {
                            ("不再提醒", DiagActionKind::DismissSlowPeer(peer_id.to_owned()))
                        }),
                    )
                }
                Some(MemberPathKind::Relay) => (
                    DiagStepTone::Green,
                    format!("与 {peer_name} 连接稳定{rtt_paren}"),
                    "日常协作与远程桌面均可流畅使用。".to_owned(),
                    DiagStepRow {
                        tone: DiagStepTone::Green,
                        title: "连接路径".into(),
                        detail: format!("中转连接顺畅{rtt_paren}"),
                    },
                    (
                        "重新尝试直连",
                        DiagActionKind::ReprobeMemberDirect(peer_id.to_owned()),
                    ),
                    Some(("复制排障摘要", DiagActionKind::CopySummary)),
                ),
                None => (
                    DiagStepTone::Green,
                    format!("与 {peer_name} 连接正常{rtt_paren}"),
                    "当前会话已建立，所有协作功能可正常使用。".to_owned(),
                    DiagStepRow {
                        tone: DiagStepTone::Green,
                        title: "连接路径".into(),
                        detail: format!("已连接{rtt_paren}"),
                    },
                    ("重新检测", DiagActionKind::RunNetcheck),
                    Some(("复制排障摘要", DiagActionKind::CopySummary)),
                ),
            };

            return PeerCheckupReport {
                peer_id: peer_id.to_owned(),
                peer_name,
                tone,
                headline,
                body,
                steps: [step0, step1, step2],
                primary_action,
                secondary_action,
                auto_ping_needed: false,
                tech_lines,
            };
        }

        // Offline: strict causal attribution along N0 -> N1 -> N2 -> N3.
        let (tone, headline, body, step2, primary_action, secondary_action, auto_ping_needed) =
            match n0 {
                LocalServiceNode::Paused => (
                    DiagStepTone::Amber,
                    "已暂停同步".to_owned(),
                    format!("恢复同步后将自动重新连接 {peer_name}。"),
                    DiagStepRow {
                        tone: DiagStepTone::Muted,
                        title: "对方设备".into(),
                        detail: "同步暂停期间未连接".into(),
                    },
                    ("恢复同步", DiagActionKind::ResumeNetwork),
                    None,
                    false,
                ),
                LocalServiceNode::Disconnected => (
                    DiagStepTone::Red,
                    "后台服务未运行".to_owned(),
                    format!("请先启动或重连本机后台服务，随后会自动连接 {peer_name}。"),
                    DiagStepRow {
                        tone: DiagStepTone::Muted,
                        title: "对方设备".into(),
                        detail: "待后台服务恢复".into(),
                    },
                    ("启动/重连服务", DiagActionKind::StartOrReconnectService),
                    Some(("复制排障摘要", DiagActionKind::CopySummary)),
                    false,
                ),
                LocalServiceNode::Starting => (
                    DiagStepTone::BlueInfo,
                    "正在启动服务…".to_owned(),
                    format!("后台服务启动完成后会自动连接 {peer_name}，请稍候。"),
                    DiagStepRow {
                        tone: DiagStepTone::Muted,
                        title: "对方设备".into(),
                        detail: "等待服务就绪".into(),
                    },
                    ("重新检测", DiagActionKind::RunNetcheck),
                    None,
                    false,
                ),
                LocalServiceNode::Ok => {
                    if n1 == LanNode::NoInterface {
                        (
                            DiagStepTone::Red,
                            "未检测到 Wi-Fi 或有线网络".to_owned(),
                            format!("本机当前无可用网络，请连接 Wi-Fi 或网线后再连接 {peer_name}。"),
                            DiagStepRow {
                                tone: DiagStepTone::Muted,
                                title: "对方设备".into(),
                                detail: "待本机网络恢复".into(),
                            },
                            ("重新检测", DiagActionKind::RunNetcheck),
                            Some(("复制排障摘要", DiagActionKind::CopySummary)),
                            false,
                        )
                    } else if n2 == WanNode::CaptivePortal {
                        (
                            DiagStepTone::Amber,
                            "当前 Wi-Fi 需要网页登录认证".to_owned(),
                            format!("请先在浏览器完成 Wi-Fi 登录认证，再点击重新检测连接 {peer_name}。"),
                            DiagStepRow {
                                tone: DiagStepTone::Muted,
                                title: "对方设备".into(),
                                detail: "待网络认证完成".into(),
                            },
                            ("重新检测", DiagActionKind::RunNetcheck),
                            Some(("复制排障摘要", DiagActionKind::CopySummary)),
                            false,
                        )
                    } else if n2 == WanNode::LanOnlyNoWan {
                        let s2_detail = if facts.ping_in_flight {
                            "正在局域网内探测对方…"
                        } else if facts.last_ping_failed {
                            "局域网内未探测到对方"
                        } else {
                            "当前未连上对方"
                        };
                        (
                            DiagStepTone::Amber,
                            format!("当前无外网，未连上 {peer_name}"),
                            format!(
                                "当前无外网，仅可连同一局域网设备。若 {peer_name} 在身边，请确认连同一 Wi-Fi、未开访客隔离或「公用网络」防火墙拦截。"
                            ),
                            DiagStepRow {
                                tone: if facts.ping_in_flight {
                                    DiagStepTone::BlueInfo
                                } else {
                                    DiagStepTone::Amber
                                },
                                title: "对方设备".into(),
                                detail: s2_detail.into(),
                            },
                            ("重新探测", DiagActionKind::PingPeer(peer_id.to_owned())),
                            Some(("复制排障摘要", DiagActionKind::CopySummary)),
                            !facts.ping_in_flight,
                        )
                    } else if relay_off
                        && matches!(n2, WanNode::RelayFallback | WanNode::UdpRestricted)
                    {
                        (
                            DiagStepTone::Amber,
                            format!("数据中转已关闭，未连上 {peer_name}"),
                            "当前网络限制直连，而你已手动关闭数据中转。开启数据中转后即可恢复连接。".to_owned(),
                            DiagStepRow {
                                tone: DiagStepTone::Amber,
                                title: "对方设备".into(),
                                detail: "需要中转协助建连".into(),
                            },
                            ("开启数据中转", DiagActionKind::EnableDataRelay),
                            Some(("重新探测", DiagActionKind::PingPeer(peer_id.to_owned()))),
                            false,
                        )
                    } else {
                        let s2_detail = if facts.ping_in_flight {
                            "正在重新探测对方是否在线…"
                        } else if facts.last_ping_failed {
                            "探测无响应（对方可能离线或休眠）"
                        } else {
                            "当前未连上对方设备"
                        };
                        (
                            DiagStepTone::Amber,
                            format!("未连上 {peer_name}（本机网络正常）"),
                            format!(
                                "未连上 {peer_name}（本机网络正常）。请确认 {peer_name} 已开机并运行 MioCube（手机可能被省电策略暂停后台）。"
                            ),
                            DiagStepRow {
                                tone: if facts.ping_in_flight {
                                    DiagStepTone::BlueInfo
                                } else {
                                    DiagStepTone::Amber
                                },
                                title: "对方设备".into(),
                                detail: s2_detail.into(),
                            },
                            ("重新探测", DiagActionKind::PingPeer(peer_id.to_owned())),
                            Some(("复制排障摘要", DiagActionKind::CopySummary)),
                            !facts.ping_in_flight,
                        )
                    }
                }
            };

        PeerCheckupReport {
            peer_id: peer_id.to_owned(),
            peer_name,
            tone,
            headline,
            body,
            steps: [step0, step1, step2],
            primary_action,
            secondary_action,
            auto_ping_needed,
            tech_lines,
        }
    })
}

/// Builds a redacted clipboard summary combining the active Causal DAG conclusion,
/// step breakdown, full `tech_lines`, and the base diagnostic summary text.
pub(crate) fn format_checkup_clipboard_summary(ui: Ui, base_summary: &str) -> String {
    let mut lines = Vec::new();
    if let Some(peer_id) = ui.diag_focus_peer.get_untracked() {
        let report = evaluate_peer_checkup(ui, &peer_id);
        lines.push(format!("诊断视角：单设备（{}）", report.peer_name));
        lines.push(format!("因果结论：{}", report.headline));
        if !report.body.is_empty() {
            lines.push(format!("原因说明：{}", report.body));
        }
        for step in &report.steps {
            lines.push(format!("- {}：{}", step.title, step.detail));
        }
        if !report.tech_lines.is_empty() {
            lines.push("技术参数：".to_owned());
            for tech in &report.tech_lines {
                lines.push(format!("  {}", crate::sanitize_diagnostic_text(tech)));
            }
        }
    } else {
        let report = evaluate_global_checkup(ui);
        lines.push("诊断视角：全网概况".to_owned());
        lines.push(format!("因果结论：{}", report.headline));
        if !report.subtitle.is_empty() {
            lines.push(format!("原因说明：{}", report.subtitle));
        }
        for step in &report.steps {
            lines.push(format!("- {}：{}", step.title, step.detail));
        }
        if !report.tech_lines.is_empty() {
            lines.push("技术参数：".to_owned());
            for tech in &report.tech_lines {
                lines.push(format!("  {}", crate::sanitize_diagnostic_text(tech)));
            }
        }
    }
    if !base_summary.trim().is_empty() {
        lines.push(String::new());
        for line in base_summary.trim().lines() {
            lines.push(crate::sanitize_diagnostic_text(line));
        }
    }
    lines.join("\n")
}

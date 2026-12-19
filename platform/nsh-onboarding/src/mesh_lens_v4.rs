//! Scheme E2 Mesh Lens (Variant B): 1 anodized obsidian local beacon + cold
//! titanium peer nameplate gallery, side-by-side remote LAN subnet routes
//! (4via6), collapsible real ACL drawer, and 4 self-contained modal sheets.
//! Zero jumps back to legacy 5-Tab `Route::Network` or `Route::Links`.

use std::{
    cell::{Cell, RefCell},
    collections::BTreeSet,
    net::{Ipv4Addr, Ipv6Addr},
    rc::Rc,
};

use miocube_types::{
    NodeId, VerifyingKeyId,
    host_ipc::AclService,
    virtual_network::{
        LocalVipConflict, OverlayProbeState, PeerVirtualIpDto, SubnetAcceptMode,
        SubnetApprovalAction, SubnetOfferApproval, SubnetOfferDto, SubnetRouteBlockReason,
        SubnetRouteViewDto, VirtualNetworkProto, VirtualNetworkRuleEffect,
        VirtualNetworkSelectorDto, VirtualNetworkStatusDto,
    },
};
use nsh_base::{button, input};
use nsh_core::{
    Color,
    element::{AnyElement, dynamic, set_clipboard},
    prelude::*,
};

use crate::{
    Overlay, Ui,
    node::{Action, Device, Snapshot, virtual_network_key},
    terminal_launch::{self, LaunchOutcome},
    ui_icons::{UiIcon, icon_view},
    ui_kit::{
        ButtonVariant, Tone, UiPalette, action_button, action_button_sm, action_button_xs,
        apple_group_card, apple_list_row, apple_seg_bar, apple_seg_item, apple_sheet, badge,
        empty_state, inline_note, ios_switch, obsidian_stage, short_node_id,
    },
};

thread_local! {
    static INITIAL_NET_CONFIG_POOL_OPEN: Cell<bool> = const { Cell::new(false) };
    static INITIAL_CALC_SITE_ID: RefCell<Option<String>> = const { RefCell::new(None) };
}

const POOL_PRESETS: [(&str, &str); 4] = [
    ("10.220.0.0/16", "推荐 · 避开 Tailscale 等常见网段"),
    ("172.24.0.0/16", "私网保留段"),
    ("100.96.0.0/12", "CGNAT 高位段"),
    ("100.64.0.0/10", "默认段 · 可能与 Tailscale 重叠"),
];

const ACL_TEMPLATES: [(&str, &str, &str, &str); 3] = [
    ("开发调试", "TCP :22, :3000-9000", "放行 SSH 与常用本地开发端口", "22, 3000-9000"),
    ("内网网页", "TCP :80, :443", "放行 HTTP / HTTPS 网页管理界面", "80, 443"),
    ("数据库服务", "TCP :5432, :6379", "放行 PostgreSQL 与 Redis 端口", "5432, 6379"),
];

fn open_net_config_sheet(ui: Ui, open_pool: bool) {
    INITIAL_NET_CONFIG_POOL_OPEN.with(|slot| slot.set(open_pool));
    ui.overlay.set(Some(Overlay::MeshNetConfig));
}

fn open_publish_subnet_sheet(ui: Ui) {
    ui.overlay.set(Some(Overlay::MeshPublishSubnet));
}

fn open_calc_4via6_sheet(ui: Ui, site_id: Option<String>) {
    INITIAL_CALC_SITE_ID.with(|slot| *slot.borrow_mut() = site_id);
    ui.overlay.set(Some(Overlay::MeshCalc4via6));
}

fn open_add_rule_sheet(ui: Ui) {
    ui.overlay.set(Some(Overlay::MeshAddRule));
}

fn is_dark_palette(p: UiPalette) -> bool {
    p.bg_card == UiPalette::dark().bg_card
}

fn purple_pill_colors(p: UiPalette) -> (Color, Color, Color) {
    if is_dark_palette(p) {
        (
            Color::rgba(46, 26, 71, 255),
            Color::rgba(107, 63, 160, 255),
            Color::rgba(216, 180, 254, 255),
        )
    } else {
        (
            Color::rgba(245, 240, 255, 255),
            Color::rgba(221, 206, 255, 255),
            Color::rgba(109, 40, 217, 255),
        )
    }
}

fn plate_stage_bg(p: UiPalette) -> Color {
    if is_dark_palette(p) {
        p.bg_subtle
    } else {
        Color::rgba(244, 246, 250, 255)
    }
}

fn soft_blue_colors(p: UiPalette) -> (Color, Color, Color) {
    (p.accent_soft, p.accent_border, p.accent_ink)
}

fn styled_input(p: UiPalette) -> nsh_base::Input {
    input()
        .w_full()
        .h(px(34.0))
        .px(px(10.0))
        .rounded(px(8.0))
        .border_1()
        .border_color(p.border_strong)
        .bg(p.bg_card)
        .text_color(p.text_1)
        .focus(|style| style.border_color(p.accent))
}

fn local_device_name(snapshot: &Snapshot) -> String {
    snapshot
        .display_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            snapshot
                .devices
                .iter()
                .find(|d| d.own)
                .and_then(|d| d.display_name.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        })
        .unwrap_or_else(|| "本机".to_owned())
}

fn local_provider_key(snapshot: &Snapshot) -> Option<VerifyingKeyId> {
    snapshot
        .devices
        .iter()
        .find(|d| d.own)
        .and_then(|d| virtual_network_key(&d.id).ok())
}

fn device_short_label(devices: &[Device], id: VerifyingKeyId) -> String {
    devices
        .iter()
        .find(|d| virtual_network_key(&d.id).ok() == Some(id))
        .map(|d| {
            d.display_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| short_node_id(&d.id))
        })
        .unwrap_or_else(|| short_node_id(&id.to_string()))
}

fn peer_alias(peer: &PeerVirtualIpDto) -> String {
    let trimmed = peer.alias.trim();
    if trimmed.is_empty() {
        short_node_id(&peer.peer.to_string())
    } else {
        trimmed.to_owned()
    }
}

fn site_display_name(route: &SubnetRouteViewDto) -> String {
    route
        .label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| route.route_id.clone())
}

fn peer_can_ssh(snapshot: &Snapshot, peer: VerifyingKeyId) -> bool {
    let Ok(node_id) = peer.to_string().parse::<NodeId>() else {
        return false;
    };
    let Some(remote) = snapshot
        .host_features
        .as_ref()
        .and_then(|f| f.remote_acl.as_ref())
    else {
        return false;
    };
    remote.services.iter().any(|svc| {
        svc.provider == node_id
            && svc.service == AclService::Terminal
            && svc.supported != Some(false)
            && svc.enabled != Some(false)
            && svc.allowed
    })
}

fn peer_link_info(snapshot: &Snapshot, peer: &PeerVirtualIpDto) -> (String, bool, bool) {
    #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
    {
        let raw = snapshot
            .links
            .peer_route_label(&peer.peer.to_string(), &snapshot.devices);
        if raw != "当前无连接" && raw != "未选中路径" {
            let compact = raw
                .replace("直连 · 内网 ", "直连 ")
                .replace("直连 · 公网 ", "直连 ")
                .replace("直连 · 虚拟隧道 ", "直连 ")
                .replace("直连 · 未知 ", "直连 ");
            let is_relay = compact.contains("中继");
            return (compact, is_relay || peer.conflict_unresolved, false);
        }
    }
    #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
    let _ = snapshot;

    if peer.conflict_unresolved {
        ("地址冲突".to_owned(), true, false)
    } else if peer.online {
        ("在线".to_owned(), false, false)
    } else {
        ("离线".to_owned(), false, false)
    }
}

fn peer_exit_role(routes: &[SubnetRouteViewDto], peer: VerifyingKeyId) -> Option<String> {
    for route in routes {
        if route.primary_provider == Some(peer) {
            return Some(format!("{} 出口", site_display_name(route)));
        }
    }
    for route in routes {
        if route.offers.iter().any(|offer| {
            offer.provider == peer
                && offer.approval == SubnetOfferApproval::Approved
                && route.primary_provider != Some(peer)
        }) {
            return Some(format!("{} 备出口", site_display_name(route)));
        }
    }
    None
}

fn android_vpn_revoked(snapshot: &Snapshot) -> bool {
    #[cfg(any(target_os = "android", test))]
    {
        snapshot
            .virtual_network_runtime
            .as_ref()
            .is_some_and(|runtime| {
                runtime.authorization_state
                    == miocube_types::virtual_network::VpnAuthorizationState::Revoked
            })
    }
    #[cfg(not(any(target_os = "android", test)))]
    {
        let _ = snapshot;
        false
    }
}

fn valid_ipv4_cidr(value: &str) -> bool {
    value.trim().split_once('/').is_some_and(|(addr, bits)| {
        addr.parse::<Ipv4Addr>().is_ok() && bits.parse::<u8>().is_ok_and(|b| b <= 32)
    })
}

fn valid_ipv6_ula_48(value: &str) -> bool {
    value.trim().split_once('/').is_some_and(|(addr, bits)| {
        let Ok(v6) = addr.parse::<Ipv6Addr>() else {
            return false;
        };
        let Ok(len) = bits.parse::<u8>() else {
            return false;
        };
        let seg0 = v6.segments()[0];
        len == 48 && (seg0 & 0xfe00) == 0xfc00
    })
}

fn ipv4_in_cidr(ip: Ipv4Addr, cidr: &str) -> bool {
    let Some((base_str, bits_str)) = cidr.trim().split_once('/') else {
        return true;
    };
    let Ok(base) = base_str.parse::<Ipv4Addr>() else {
        return true;
    };
    let Ok(bits) = bits_str.parse::<u8>() else {
        return true;
    };
    if bits > 32 {
        return true;
    }
    let mask = if bits == 0 {
        0u32
    } else {
        u32::MAX << (32 - bits)
    };
    (u32::from(ip) & mask) == (u32::from(base) & mask)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Calc4via6Result {
    ipv6: String,
    http_url: String,
    ping_cmd: String,
    warn: Option<String>,
}

fn calc_4via6(
    via6_prefix: &str,
    site_cidr: Option<&str>,
    raw_ip: &str,
) -> Result<Calc4via6Result, &'static str> {
    let trimmed_ip = raw_ip.trim();
    let Ok(ipv4) = trimmed_ip.parse::<Ipv4Addr>() else {
        return Err("请输入合法的 IPv4 地址（例如 192.168.1.100）");
    };
    let o = ipv4.octets();
    if o[0] == 0 || o[0] == 127 || o[0] >= 224 || o[3] == 0 || o[3] == 255 {
        return Err("请输入有效的局域网设备 IPv4（不含回环、广播或网段首尾地址）");
    }

    let prefix_trimmed = via6_prefix.trim();
    let (prefix_addr_str, prefix_bits_str) = prefix_trimmed
        .split_once('/')
        .unwrap_or((prefix_trimmed, "96"));
    let Ok(base_v6) = prefix_addr_str.parse::<Ipv6Addr>() else {
        return Err("当前站点的 4via6 /96 前缀无效，请确认站点配置。");
    };
    if prefix_bits_str != "96" {
        return Err("4via6 站点前缀必须为 /96。");
    }

    let segs = base_v6.segments();
    let hi = u16::from_be_bytes([o[0], o[1]]);
    let lo = u16::from_be_bytes([o[2], o[3]]);

    let ipv6 = if let Some(head) = prefix_addr_str.strip_suffix("::") {
        let group_count = if head.is_empty() {
            0
        } else {
            head.split(':').count()
        };
        if group_count == 6 {
            format!("{head}:{hi:04x}:{lo:04x}")
        } else if group_count < 6 && !head.contains("::") {
            format!("{head}::{hi:04x}:{lo:04x}")
        } else {
            Ipv6Addr::new(segs[0], segs[1], segs[2], segs[3], segs[4], segs[5], hi, lo).to_string()
        }
    } else {
        Ipv6Addr::new(segs[0], segs[1], segs[2], segs[3], segs[4], segs[5], hi, lo).to_string()
    };

    let warn = site_cidr.and_then(|cidr| {
        if ipv4_in_cidr(ipv4, cidr) {
            None
        } else {
            Some(format!(
                "提示：该地址不在当前所选站点 {cidr} 网段内，请确认目标站点。"
            ))
        }
    });

    let http_url = format!("http://[{ipv6}]");
    let ping_cmd = format!("ping -6 {ipv6}");
    Ok(Calc4via6Result {
        ipv6,
        http_url,
        ping_cmd,
        warn,
    })
}

fn site_shortcuts(cidr: &str) -> Vec<(String, String)> {
    let Some((base_str, _)) = cidr.trim().split_once('/') else {
        return Vec::new();
    };
    let Ok(base) = base_str.parse::<Ipv4Addr>() else {
        return Vec::new();
    };
    let [a, b, c, _] = base.octets();
    vec![
        ("网关 .1".to_owned(), format!("{a}.{b}.{c}.1")),
        (".2".to_owned(), format!("{a}.{b}.{c}.2")),
        (".10".to_owned(), format!("{a}.{b}.{c}.10")),
        (".50".to_owned(), format!("{a}.{b}.{c}.50")),
    ]
}

fn default_ip_for_cidr(cidr: &str) -> String {
    site_shortcuts(cidr)
        .last()
        .map(|(_, ip)| ip.clone())
        .unwrap_or_else(|| "192.168.1.100".to_owned())
}

fn format_selector(selector: &VirtualNetworkSelectorDto) -> String {
    let proto = match selector.proto {
        None => "全部协议",
        Some(VirtualNetworkProto::Tcp) => "TCP",
        Some(VirtualNetworkProto::Udp) => "UDP",
        Some(VirtualNetworkProto::Icmp) => "ICMP",
    };
    match (selector.port_start, selector.port_end) {
        (Some(start), Some(end)) if start != end => format!("{proto} :{start}-{end}"),
        (Some(port), _) => format!("{proto} :{port}"),
        (None, _) => {
            if selector.proto.is_none() {
                "全部协议/端口".to_owned()
            } else {
                format!("{proto} 全部端口")
            }
        }
    }
}

fn parse_ports_spec(
    proto: Option<VirtualNetworkProto>,
    raw_ports: &str,
) -> Result<Vec<VirtualNetworkSelectorDto>, &'static str> {
    let trimmed = raw_ports.trim();
    if trimmed.is_empty() {
        return Ok(vec![VirtualNetworkSelectorDto {
            proto,
            port_start: None,
            port_end: None,
        }]);
    }
    if !matches!(
        proto,
        Some(VirtualNetworkProto::Tcp | VirtualNetworkProto::Udp)
    ) {
        return Err("仅 TCP 或 UDP 规则支持指定端口或区间。");
    }
    const INVALID: &str = "请输入有效端口或区间（1–65535，如 22、8000-8100 或 22, 3000-9000）。";
    let mut selectors = Vec::new();
    for token in trimmed.split([',', '，']) {
        let part = token.trim().trim_start_matches(':');
        if part.is_empty() {
            continue;
        }
        let (start_str, end_str) = part.split_once('-').unwrap_or((part, part));
        let start = start_str.trim().parse::<u16>().map_err(|_| INVALID)?;
        let end = end_str.trim().parse::<u16>().map_err(|_| INVALID)?;
        if start == 0 || start > end {
            return Err(INVALID);
        }
        selectors.push(VirtualNetworkSelectorDto {
            proto,
            port_start: Some(start),
            port_end: Some(end),
        });
    }
    if selectors.is_empty() {
        return Err(INVALID);
    }
    Ok(selectors)
}

fn preferred_accept_mode(route: &SubnetRouteViewDto) -> SubnetAcceptMode {
    if let Some(mode) = route.accept_mode
        && route.preflight(mode).is_available()
    {
        return mode;
    }
    if route.via6_preflight.is_available() {
        SubnetAcceptMode::Via6
    } else if route.bare_ipv4_preflight.is_available() {
        SubnetAcceptMode::BareIpv4
    } else {
        SubnetAcceptMode::Via6
    }
}

fn route_block_note(reason: SubnetRouteBlockReason) -> &'static str {
    match reason {
        SubnetRouteBlockReason::LocalOverlap => "与本机物理网段重叠",
        SubnetRouteBlockReason::RemoteOverlap => "与其他远端站点网段重叠",
        SubnetRouteBlockReason::PoolOverlap => "与私网地址池重叠",
        SubnetRouteBlockReason::SiteIdCollision => "站点编号冲突",
        SubnetRouteBlockReason::Via6PrefixUnavailable => "缺少可用 4via6 前缀",
        SubnetRouteBlockReason::PhysicalPrecedenceUnavailable => "需改用 4via6 访问",
        SubnetRouteBlockReason::ApprovalConflict => "审批存在冲突",
        SubnetRouteBlockReason::NotApproved => "待管理员审批",
        SubnetRouteBlockReason::UnsupportedPlatform => "当前平台不支持",
        SubnetRouteBlockReason::Disabled => "路由尚未启用",
    }
}

fn section_head_row(title: &'static str, right: impl IntoElement, p: UiPalette) -> View {
    view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .child(
            text(title)
                .text_size(px(13.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text_1),
        )
        .child(right)
}

fn alert_bar(
    message: impl Into<String>,
    red: bool,
    actions: View,
    p: UiPalette,
) -> View {
    let (bg, border, ink) = if red {
        (p.red_soft, p.red_border, p.red_ink)
    } else {
        (p.amber_soft, p.amber_border, p.amber_ink)
    };
    view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .px(px(14.0))
        .py(px(10.0))
        .rounded(px(14.0))
        .bg(bg)
        .border_1()
        .border_color(border)
        .child(
            text(message.into())
                .flex_1()
                .min_w(px(180.0))
                .text_size(px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(ink),
        )
        .child(actions)
}

fn led_dot(size: f32, color: Color) -> View {
    view()
        .size(px(size))
        .flex_shrink_0()
        .rounded_full()
        .bg(color)
}

pub(crate) fn render(ui: Ui, p: UiPalette) -> AnyElement {
    let gallery_expanded = signal(false);
    let rules_open = signal(false);
    let acl_filter = signal(String::from("all"));
    let acl_requested = Rc::new(Cell::new(false));
    let acl_requested_effect = acl_requested.clone();
    effect(move || {
        if acl_requested_effect.get() {
            return;
        }
        let should_fetch = ui.state.with(|s| {
            s.virtual_network.as_ref().is_some_and(|v| v.enabled)
                && s.acl_view().rules().is_none()
                && s.virtual_network_member().is_ok()
        });
        if should_fetch {
            acl_requested_effect.set(true);
            ui.send(Action::RefreshVirtualNetworkAcl { provider: None });
        }
    });

    let columns = computed(move || {
        let w = ui.devices_home.width.get();
        if w >= 1040.0 {
            3u16
        } else if w >= 640.0 {
            2u16
        } else {
            1u16
        }
    });
    let site_columns = computed(move || {
        if ui.devices_home.width.get() >= 860.0 {
            2u16
        } else {
            1u16
        }
    });
    let is_compact = computed(move || ui.devices_home.width.get() < 640.0);
    let padding = move || px(if ui.devices_home.width.get() < 780.0 { 14.0 } else { 28.0 });

    scroll()
        .flex_1()
        .min_h(px(0.0))
        .bg(p.bg_canvas)
        .child(
            view()
                .flex_col()
                .gap(px(20.0))
                .px(padding)
                .py(px(18.0))
                .child(dynamic(move || {
                    let snapshot = ui.state.get();
                    let Some(status) = snapshot.virtual_network.clone() else {
                        return render_loading_or_unavailable(ui, &snapshot, p);
                    };

                    let compact = is_compact.get();
                    let local_name = local_device_name(&snapshot);
                    let local_key = local_provider_key(&snapshot);
                    let is_revoked = android_vpn_revoked(&snapshot);
                    let peer_online_count = status.peers.iter().filter(|peer| peer.online).count();

                    // Paused state: converge to single constrained Obsidian Beacon + quiet white strip.
                    if !status.enabled {
                        return render_paused_view(
                            ui,
                            &snapshot,
                            &status,
                            local_name,
                            peer_online_count,
                            is_revoked,
                            compact,
                            p,
                        );
                    }

                    let mut root = view().flex_col().gap(px(22.0));

                    // Seg 1: 私网设备 (Header + Event-driven Alerts + Beacon & Peer Gallery)
                    let mut seg1 = view().flex_col().gap(px(10.0)).child(section_head_row(
                        "私网设备",
                        text("点地址即复制")
                            .text_size(px(11.5))
                            .text_color(p.text_3),
                        p,
                    ));

                    let alerts = render_global_alerts(ui, &snapshot, &status, is_revoked, p);
                    if let Some(alerts_view) = alerts {
                        seg1 = seg1.child(alerts_view);
                    }

                    let beacon = local_beacon_card(
                        ui,
                        &snapshot,
                        &status,
                        local_name,
                        peer_online_count,
                        is_revoked,
                        p,
                    );

                    const MAX_VISIBLE_PEERS: usize = 5;
                    let total_peers = status.peers.len();
                    let has_overflow = total_peers > MAX_VISIBLE_PEERS;
                    let expanded = gallery_expanded.get();
                    let visible_peers: Vec<PeerVirtualIpDto> = if !has_overflow || expanded {
                        status.peers.clone()
                    } else {
                        status.peers.iter().take(MAX_VISIBLE_PEERS).cloned().collect()
                    };

                    if compact {
                        seg1 = seg1.child(beacon);
                        if !visible_peers.is_empty() {
                            let mut list = apple_group_card(p).rounded(px(18.0));
                            for (idx, peer) in visible_peers.into_iter().enumerate() {
                                list = list.child(peer_mobile_row(
                                    ui,
                                    &snapshot,
                                    &status.routes,
                                    peer,
                                    idx > 0,
                                    p,
                                ));
                            }
                            seg1 = seg1.child(list);
                        }
                    } else {
                        let mut grid = view().grid().grid_cols(columns).gap(px(12.0)).child(beacon);
                        for peer in visible_peers {
                            grid = grid.child(peer_nameplate_card(
                                ui,
                                &snapshot,
                                &status.routes,
                                peer,
                                p,
                            ));
                        }
                        seg1 = seg1.child(grid);
                    }

                    if has_overflow {
                        let remaining = total_peers - MAX_VISIBLE_PEERS;
                        let toggle_label = if expanded {
                            "收起其余设备 ▴".to_owned()
                        } else {
                            format!("展开其余 {remaining} 台设备 ▾")
                        };
                        seg1 = seg1.child(
                            button()
                                .w_full()
                                .h(px(36.0))
                                .rounded(px(12.0))
                                .bg(p.bg_card)
                                .border_1()
                                .border_color(p.border)
                                .items_center()
                                .justify_center()
                                .hover(|s| s.bg(p.bg_hover))
                                .on_press(move || gallery_expanded.update(|v| *v = !*v))
                                .child(
                                    text(toggle_label)
                                        .text_size(px(12.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.text_2),
                                ),
                        );
                    }

                    root = root.child(seg1);

                    // Seg 2: 远端局域网
                    root = root.child(render_remote_lan_section(
                        ui,
                        &snapshot,
                        &status,
                        local_key,
                        site_columns,
                        p,
                    ));

                    // Seg 3: 私网访问规则 (Collapsible Drawer)
                    root = root.child(render_acl_drawer(
                        ui,
                        &snapshot,
                        &status,
                        rules_open,
                        acl_filter,
                        p,
                    ));

                    root.into_element()
                })),
        )
        .into_element()
}

fn render_loading_or_unavailable(ui: Ui, snapshot: &Snapshot, p: UiPalette) -> AnyElement {
    let title = if snapshot.guest_mode {
        "访客模式不提供虚拟私网"
    } else {
        "私网状态尚未就绪"
    };
    let detail = if snapshot.guest_mode {
        "虚拟私网仅向正式加入网络的成员设备开放。"
    } else {
        "正在同步虚拟私网配置，或当前节点暂未加载私网模块。"
    };
    view()
        .flex_col()
        .gap(px(12.0))
        .child(section_head_row(
            "私网设备",
            text("等待同步").text_size(px(11.5)).text_color(p.text_3),
            p,
        ))
        .child(
            apple_group_card(p)
                .p(px(16.0))
                .items_center()
                .gap(px(10.0))
                .child(empty_state(title, detail, p))
                .child((!snapshot.guest_mode).then(|| {
                    action_button_sm("重新同步", ButtonVariant::Secondary, p, move || {
                        ui.send(Action::RefreshVirtualNetwork)
                    })
                })),
        )
        .into_element()
}

#[allow(clippy::too_many_arguments)]
fn render_paused_view(
    ui: Ui,
    snapshot: &Snapshot,
    status: &VirtualNetworkStatusDto,
    local_name: String,
    peer_online_count: usize,
    is_revoked: bool,
    compact: bool,
    p: UiPalette,
) -> AnyElement {
    let can_enable = status.can_manage_local && status.supported && !snapshot.virtual_network_stale;
    let beacon = local_beacon_card(
        ui,
        snapshot,
        status,
        local_name,
        peer_online_count,
        is_revoked,
        p,
    );
    let beacon_wrap = if compact {
        view().w_full().child(beacon)
    } else {
        view().w_full().max_w(px(396.0)).child(beacon)
    };

    let (sb_bg, sb_border, sb_ink) = soft_blue_colors(p);

    let mut col = view().flex_col().gap(px(12.0)).child(section_head_row(
        "私网设备",
        text("已暂停").text_size(px(11.5)).text_color(p.text_3),
        p,
    ));

    if !status.supported {
        let reason = status
            .unsupported_reason
            .clone()
            .unwrap_or_else(|| "当前平台或运行模式暂不支持虚拟网卡私网。".to_owned());
        col = col.child(alert_bar(
            reason,
            false,
            view().child(action_button_xs(
                "打开自诊断 ›",
                ButtonVariant::Secondary,
                p,
                move || ui.overlay.set(Some(Overlay::Diag)),
            )),
            p,
        ));
    }

    col = col.child(beacon_wrap).child(
        view()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .px(px(16.0))
            .py(px(13.0))
            .rounded(px(16.0))
            .bg(p.bg_card)
            .border_1()
            .border_color(p.border)
            .child(
                text("已暂停虚拟私网 · 日常文件、剪贴板与串流不受影响，开启上方开关即可恢复所有成员私网地址与路由")
                    .flex_1()
                    .min_w(px(200.0))
                    .text_size(px(12.5))
                    .text_color(p.text_2),
            )
            .child(
                button()
                    .h(px(29.0))
                    .px(px(12.0))
                    .rounded(px(8.0))
                    .bg(sb_bg)
                    .border_1()
                    .border_color(sb_border)
                    .items_center()
                    .justify_center()
                    .disabled(!can_enable)
                    .on_press(move || ui.send(Action::SetVirtualNetworkEnabled(true)))
                    .child(
                        text("重新开启")
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(sb_ink),
                    ),
            ),
    );

    col.into_element()
}

fn render_global_alerts(
    ui: Ui,
    snapshot: &Snapshot,
    status: &VirtualNetworkStatusDto,
    is_revoked: bool,
    p: UiPalette,
) -> Option<View> {
    let mut stack = view().flex_col().gap(px(8.0));
    let mut count = 0usize;

    if !status.supported {
        let reason = status
            .unsupported_reason
            .clone()
            .unwrap_or_else(|| "当前宿主暂不支持虚拟网卡私网。".to_owned());
        stack = stack.child(alert_bar(
            reason,
            false,
            view().child(action_button_xs(
                "打开自诊断 ›",
                ButtonVariant::Secondary,
                p,
                move || ui.overlay.set(Some(Overlay::Diag)),
            )),
            p,
        ));
        count += 1;
    }

    if !status.pool_overlay_warnings.is_empty() {
        let detail = status.pool_overlay_warnings.join("；");
        let msg = format!(
            "私网网段与本机其他虚拟网重叠（{}）：{}",
            status.pool.ipv4_cidr, detail
        );
        stack = stack.child(alert_bar(
            msg,
            false,
            view().child(action_button_xs(
                "修改私网网段 ›",
                ButtonVariant::Primary,
                p,
                move || open_net_config_sheet(ui, true),
            )),
            p,
        ));
        count += 1;
    } else if let OverlayProbeState::Unavailable { reason } = &status.overlay_probe_state {
        let msg = if reason.trim().is_empty() {
            format!("暂无法检测私网网段是否重叠（{}）", status.pool.ipv4_cidr)
        } else {
            format!(
                "暂无法检测私网网段是否重叠（{}）：{}",
                status.pool.ipv4_cidr,
                reason.trim()
            )
        };
        stack = stack.child(alert_bar(
            msg,
            false,
            view()
                .flex_row()
                .flex_wrap()
                .gap(px(6.0))
                .child(action_button_xs(
                    "查看网段 ›",
                    ButtonVariant::Secondary,
                    p,
                    move || open_net_config_sheet(ui, false),
                ))
                .child(action_button_xs(
                    "打开自诊断 ›",
                    ButtonVariant::Ghost,
                    p,
                    move || ui.overlay.set(Some(Overlay::Diag)),
                )),
            p,
        ));
        count += 1;
    }

    if status.local_conflicts.any() {
        let is_service = snapshot.runtime_mode.is_service_attached();
        let has_physical = matches!(
            status.local_conflicts.ipv4,
            Some(LocalVipConflict::PhysicalOverlap)
        ) || matches!(
            status.local_conflicts.ipv6,
            Some(LocalVipConflict::PhysicalOverlap)
        );
        let msg = if status.local_conflicts.ipv4.is_some() {
            if has_physical {
                "本机虚拟 IPv4 与物理网段重叠已隐藏，当前可用 IPv6"
            } else {
                "本机虚拟 IPv4 冲突已隐藏，当前可用 IPv6"
            }
        } else {
            "本机虚拟 IPv6 地址存在冲突，已暂停使用"
        };

        let action_el = if status.can_claim_conflict_ip() && !is_service {
            action_button_xs("重新分配", ButtonVariant::Primary, p, move || {
                ui.send(Action::ClaimVirtualIpConflict {
                    ipv4: None,
                    ipv6: None,
                })
            })
            .disabled(snapshot.virtual_network_stale)
        } else if status.local_conflicts.needs_claim() {
            action_button_xs("复制 CLI 修复命令", ButtonVariant::Secondary, p, move || {
                let cmd = "miocube set --vnet-claim-ipv4-salt 1".to_owned();
                set_clipboard(cmd.clone());
                ui.show_toast(format!("已复制修复命令：{cmd}"));
            })
        } else {
            action_button_xs("修改私网网段 ›", ButtonVariant::Secondary, p, move || {
                open_net_config_sheet(ui, true)
            })
        };

        stack = stack.child(alert_bar(msg, false, view().child(action_el), p));
        count += 1;
    }

    if is_revoked {
        stack = stack.child(alert_bar(
            "Android VPN 权限已收回（日常文件与剪贴板不受影响）",
            true,
            view().child(action_button_xs(
                "重新授权",
                ButtonVariant::Danger,
                p,
                move || ui.send(Action::SetVirtualNetworkEnabled(true)),
            )),
            p,
        ));
        count += 1;
    }

    if snapshot.virtual_network_stale {
        stack = stack.child(inline_note(
            "私网视图正在后台同步，数据稍后自动刷新。",
            Tone::Neutral,
            p,
        ));
        count += 1;
    }

    (count > 0).then_some(stack)
}

fn local_beacon_card(
    ui: Ui,
    snapshot: &Snapshot,
    status: &VirtualNetworkStatusDto,
    local_name: String,
    peer_online_count: usize,
    is_revoked: bool,
    p: UiPalette,
) -> AnyElement {
    let enabled = status.enabled;
    let has_overlap = !status.pool_overlay_warnings.is_empty();
    let has_v4_conflict = status.local_conflicts.ipv4.is_some();
    let is_service = snapshot.runtime_mode.is_service_attached();
    let can_claim_inline = status.can_claim_conflict_ip() && !is_service;
    let can_toggle = status.can_manage_local && status.supported && !snapshot.virtual_network_stale;

    let led_color = if !enabled {
        p.dot_offline
    } else if is_revoked {
        p.red
    } else if has_v4_conflict || has_overlap || !status.running {
        p.amber
    } else {
        p.terminal_ok
    };

    let meta_text = if !enabled {
        "本机 · 已暂停".to_owned()
    } else if is_revoked {
        "本机 · 权限已收回".to_owned()
    } else {
        format!("本机 · {peer_online_count} 在线")
    };

    let v4_text = status
        .local_ipv4
        .clone()
        .unwrap_or_else(|| "待分配".to_owned());
    let has_real_v4 = status.local_ipv4.is_some();
    let v4_copy = v4_text.clone();
    let v6_opt = status.local_ipv6.clone();
    let pool_cidr = status.pool.ipv4_cidr.clone();

    let mut keys_row = view().flex_row().flex_wrap().items_center().gap(px(6.0));

    if has_v4_conflict {
        keys_row = keys_row.child(
            button()
                .h(px(26.0))
                .px(px(9.0))
                .rounded(px(7.5))
                .bg(Color::rgba(255, 159, 10, 42))
                .border_1()
                .border_color(Color::rgba(255, 159, 10, 110))
                .items_center()
                .justify_center()
                .on_press(move || {
                    if can_claim_inline {
                        ui.send(Action::ClaimVirtualIpConflict {
                            ipv4: None,
                            ipv6: None,
                        });
                    } else if is_service {
                        let cmd = "miocube set --vnet-claim-ipv4-salt 1".to_owned();
                        set_clipboard(cmd.clone());
                        ui.show_toast(format!("已复制修复命令：{cmd}"));
                    } else {
                        open_net_config_sheet(ui, true);
                    }
                })
                .child(
                    text("IPv4 冲突")
                        .text_size(px(11.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(Color::rgba(252, 211, 77, 255)),
                ),
        );
    } else {
        keys_row = keys_row.child(
            button()
                .h(px(26.0))
                .px(px(9.0))
                .rounded(px(7.5))
                .bg(Color::rgba(255, 255, 255, 36))
                .border_1()
                .border_color(Color::rgba(255, 255, 255, 62))
                .flex_row()
                .items_center()
                .gap(px(5.0))
                .hover(|s| s.bg(Color::rgba(255, 255, 255, 52)))
                .on_press(move || {
                    if has_real_v4 {
                        set_clipboard(v4_copy.clone());
                        ui.show_toast(format!("已复制本机 IPv4 {v4_copy}"));
                    }
                })
                .child(
                    text(v4_text)
                        .font_family("Consolas, monospace")
                        .text_size(px(12.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(Color::rgba(255, 255, 255, 255)),
                )
                .child(has_real_v4.then(|| icon_view(UiIcon::Copy, 11.0, p.terminal_muted))),
        );
    }

    if let Some(v6) = v6_opt {
        let v6_copy = v6.clone();
        keys_row = keys_row.child(
            button()
                .h(px(26.0))
                .px(px(9.0))
                .rounded(px(7.5))
                .bg(if has_v4_conflict {
                    Color::rgba(255, 255, 255, 36)
                } else {
                    Color::rgba(255, 255, 255, 20)
                })
                .border_1()
                .border_color(if has_v4_conflict {
                    Color::rgba(255, 255, 255, 62)
                } else {
                    Color::rgba(255, 255, 255, 34)
                })
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .hover(|s| s.bg(Color::rgba(255, 255, 255, 44)))
                .on_press(move || {
                    set_clipboard(v6_copy.clone());
                    ui.show_toast(format!("已复制本机 IPv6 {v6_copy}"));
                })
                .child(
                    text("IPv6")
                        .font_family("Consolas, monospace")
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if has_v4_conflict {
                            Color::rgba(255, 255, 255, 255)
                        } else {
                            p.terminal_text
                        }),
                )
                .child(icon_view(UiIcon::Copy, 11.0, p.terminal_muted)),
        );
    }

    let mut trigger_left = view().flex_row().items_center().gap(px(5.0)).min_w(px(0.0));
    if has_overlap {
        trigger_left = trigger_left.child(led_dot(5.5, p.amber));
    }
    trigger_left = trigger_left
        .child(
            text("私网网段")
                .text_size(px(11.0))
                .text_color(p.terminal_muted),
        )
        .child(
            text(pool_cidr)
                .font_family("Consolas, monospace")
                .text_size(px(10.5))
                .text_color(p.terminal_text),
        );

    let stage = obsidian_stage(p)
        .flex_1()
        .rounded(px(13.0))
        .px(px(11.0))
        .py(px(9.0))
        .gap(px(8.0))
        .justify_between()
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .child(led_dot(7.0, led_color))
                        .child(
                            text(local_name)
                                .text_size(px(13.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(Color::rgba(255, 255, 255, 255)),
                        )
                        .child(
                            text(meta_text)
                                .text_size(px(11.0))
                                .text_color(p.terminal_muted),
                        ),
                )
                .child(ios_switch(
                    Some(SharedString::from("虚拟私网总开关")),
                    move || enabled,
                    !can_toggle,
                    false,
                    move |next| ui.send(Action::SetVirtualNetworkEnabled(next)),
                    p,
                )),
        )
        .child(keys_row)
        .child(
            button()
                .w_full()
                .h(px(22.0))
                .px(px(4.0))
                .rounded(px(6.0))
                .flex_row()
                .items_center()
                .justify_between()
                .hover(|s| s.bg(Color::rgba(255, 255, 255, 20)))
                .on_press(move || open_net_config_sheet(ui, false))
                .child(trigger_left)
                .child(
                    text("›")
                        .text_size(px(13.0))
                        .text_color(p.terminal_muted),
                ),
        );

    // Porcelain outer shell matching peer nameplate geometry
    view()
        .flex_col()
        .min_h(px(126.0))
        .p(px(10.0))
        .rounded(px(22.0))
        .bg(p.bg_card)
        .border_1()
        .border_color(p.border)
        .child(stage)
        .into_element()
}

fn peer_quiet_key(
    label: &'static str,
    p: UiPalette,
    on_press: impl Fn() + 'static,
) -> AnyElement {
    button()
        .h(px(24.0))
        .px(px(7.0))
        .rounded(px(6.0))
        .bg(Color::TRANSPARENT)
        .items_center()
        .justify_center()
        .hover(|s| s.bg(p.accent_soft))
        .on_press(on_press)
        .child(
            text(label)
                .font_family("Consolas, monospace")
                .text_size(px(11.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text_2),
        )
        .into_element()
}

fn peer_v6_chip(ui: Ui, alias: String, v6: String, p: UiPalette) -> AnyElement {
    button()
        .h(px(20.0))
        .px(px(7.0))
        .rounded(px(6.0))
        .bg(p.bg_card)
        .border_1()
        .border_color(p.border)
        .flex_row()
        .items_center()
        .gap(px(3.0))
        .hover(|s| s.bg(p.accent_soft).border_color(p.accent_border))
        .on_press(move || {
            set_clipboard(v6.clone());
            ui.show_toast(format!("已复制 {alias} IPv6 {v6}"));
        })
        .child(
            text("v6")
                .font_family("Consolas, monospace")
                .text_size(px(10.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text_2),
        )
        .child(icon_view(UiIcon::Copy, 10.0, p.text_3))
        .into_element()
}

fn peer_nameplate_card(
    ui: Ui,
    snapshot: &Snapshot,
    routes: &[SubnetRouteViewDto],
    peer: PeerVirtualIpDto,
    p: UiPalette,
) -> AnyElement {
    let alias = peer_alias(&peer);
    let can_ssh = peer_can_ssh(snapshot, peer.peer);
    let (stat_text, is_warn, is_red) = peer_link_info(snapshot, &peer);
    let exit_role = peer_exit_role(routes, peer.peer);

    let led_color = if is_red {
        p.red
    } else if is_warn {
        p.amber
    } else if peer.online {
        p.green
    } else {
        p.dot_offline
    };
    let stat_color = if is_red {
        p.red_ink
    } else if is_warn {
        p.amber_ink
    } else {
        p.text_2
    };

    let has_v4 = peer.ipv4.is_some();
    let v4_text = peer.ipv4.clone().unwrap_or_else(|| "待分配".to_owned());
    let ping_target = if peer.conflict_unresolved {
        peer.ipv6.clone()
    } else {
        peer.ipv4.clone().or_else(|| peer.ipv6.clone())
    };

    let ip_el: AnyElement = if peer.conflict_unresolved {
        badge("IPv4 冲突", Tone::Amber, p).into_element()
    } else {
        let v4_copy = v4_text.clone();
        let alias_copy = alias.clone();
        button()
            .px(px(5.0))
            .py(px(1.0))
            .rounded(px(6.0))
            .bg(Color::TRANSPARENT)
            .hover(|s| s.bg(p.accent_soft))
            .on_press(move || {
                if has_v4 {
                    set_clipboard(v4_copy.clone());
                    ui.show_toast(format!("已复制 {alias_copy} IPv4 {v4_copy}"));
                }
            })
            .child(
                text(v4_text)
                    .font_family("Consolas, monospace")
                    .text_size(px(14.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(if has_v4 { p.text_1 } else { p.text_3 }),
            )
            .into_element()
    };

    let plate_stage = view()
        .flex_col()
        .min_h(px(62.0))
        .rounded(px(13.0))
        .px(px(10.0))
        .py(px(8.0))
        .bg(plate_stage_bg(p))
        .border_1()
        .border_color(p.border)
        .justify_between()
        .gap(px(6.0))
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .child(ip_el)
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(4.5))
                        .flex_shrink_0()
                        .child(led_dot(6.5, led_color))
                        .child(
                            text(stat_text)
                                .text_size(px(11.0))
                                .font_weight(if is_warn || is_red {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::NORMAL
                                })
                                .text_color(stat_color),
                        ),
                ),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .child(
                    peer.ipv6
                        .clone()
                        .map(|v6| peer_v6_chip(ui, alias.clone(), v6, p)),
                )
                .child(exit_role.map(|role| {
                    text(role)
                        .text_size(px(11.0))
                        .text_color(p.text_3)
                })),
        );

    let mut foot_acts = view().flex_row().items_center().gap(px(2.0)).flex_shrink_0();
    if can_ssh {
        let alias_ssh = alias.clone();
        foot_acts = foot_acts.child(peer_quiet_key("ssh", p, move || {
            let pref = ui.preferred_terminal.get_untracked();
            match terminal_launch::launch_or_copy(&alias_ssh, None, &pref) {
                LaunchOutcome::Launched(cmd) => ui.show_toast(format!("已打开终端：{cmd}")),
                LaunchOutcome::Copied(cmd) => ui.show_toast(format!("已复制命令：{cmd}")),
                LaunchOutcome::Failed(msg) => ui.show_toast(msg),
            }
        }));
    }
    if let Some(target) = ping_target {
        foot_acts = foot_acts.child(peer_quiet_key("ping", p, move || {
            let cmd = format!("ping {target}");
            set_clipboard(cmd.clone());
            ui.show_toast(format!("已复制命令：{cmd}"));
        }));
    }

    view()
        .flex_col()
        .min_h(px(126.0))
        .px(px(12.0))
        .py(px(10.0))
        .rounded(px(22.0))
        .bg(p.bg_card)
        .border_1()
        .border_color(p.border)
        .justify_between()
        .gap(px(8.0))
        .child(plate_stage)
        .child(
            view()
                .min_h(px(30.0))
                .px(px(2.0))
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    text(alias)
                        .text_size(px(14.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_1),
                )
                .child(foot_acts),
        )
        .into_element()
}

fn peer_mobile_row(
    ui: Ui,
    snapshot: &Snapshot,
    routes: &[SubnetRouteViewDto],
    peer: PeerVirtualIpDto,
    border_top: bool,
    p: UiPalette,
) -> AnyElement {
    let alias = peer_alias(&peer);
    let can_ssh = peer_can_ssh(snapshot, peer.peer);
    let (stat_text, is_warn, is_red) = peer_link_info(snapshot, &peer);
    let exit_role = peer_exit_role(routes, peer.peer);

    let led_color = if is_red {
        p.red
    } else if is_warn {
        p.amber
    } else if peer.online {
        p.green
    } else {
        p.dot_offline
    };
    let stat_color = if is_red {
        p.red_ink
    } else if is_warn {
        p.amber_ink
    } else {
        p.text_2
    };

    let has_v4 = peer.ipv4.is_some();
    let v4_text = peer.ipv4.clone().unwrap_or_else(|| "待分配".to_owned());
    let ping_target = if peer.conflict_unresolved {
        peer.ipv6.clone()
    } else {
        peer.ipv4.clone().or_else(|| peer.ipv6.clone())
    };

    let ip_chip: AnyElement = if peer.conflict_unresolved {
        badge("IPv4 冲突", Tone::Amber, p).into_element()
    } else {
        let v4_copy = v4_text.clone();
        let alias_copy = alias.clone();
        button()
            .px(px(8.0))
            .py(px(2.0))
            .rounded(px(7.0))
            .bg(plate_stage_bg(p))
            .border_1()
            .border_color(p.border)
            .on_press(move || {
                if has_v4 {
                    set_clipboard(v4_copy.clone());
                    ui.show_toast(format!("已复制 {alias_copy} IPv4 {v4_copy}"));
                }
            })
            .child(
                text(v4_text)
                    .font_family("Consolas, monospace")
                    .text_size(px(12.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(if has_v4 { p.text_1 } else { p.text_3 }),
            )
            .into_element()
    };

    let mut acts = view().flex_row().items_center().gap(px(2.0)).flex_shrink_0();
    if can_ssh {
        let alias_ssh = alias.clone();
        acts = acts.child(peer_quiet_key("ssh", p, move || {
            let pref = ui.preferred_terminal.get_untracked();
            match terminal_launch::launch_or_copy(&alias_ssh, None, &pref) {
                LaunchOutcome::Launched(cmd) => ui.show_toast(format!("已打开终端：{cmd}")),
                LaunchOutcome::Copied(cmd) => ui.show_toast(format!("已复制命令：{cmd}")),
                LaunchOutcome::Failed(msg) => ui.show_toast(msg),
            }
        }));
    }
    if let Some(target) = ping_target {
        acts = acts.child(peer_quiet_key("ping", p, move || {
            let cmd = format!("ping {target}");
            set_clipboard(cmd.clone());
            ui.show_toast(format!("已复制命令：{cmd}"));
        }));
    }

    view()
        .flex_col()
        .min_h(px(58.0))
        .px(px(13.0))
        .py(px(9.0))
        .gap(px(5.0))
        .when(border_top, |v| v.border_t_1().border_t_color(p.border))
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .child(led_dot(6.5, led_color))
                        .child(
                            text(alias.clone())
                                .text_size(px(13.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_1),
                        )
                        .child(
                            text(stat_text)
                                .text_size(px(11.0))
                                .text_color(stat_color),
                        ),
                )
                .child(ip_chip),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .child(peer.ipv6.map(|v6| peer_v6_chip(ui, alias, v6, p)))
                        .child(exit_role.map(|role| {
                            text(role).text_size(px(11.0)).text_color(p.text_3)
                        })),
                )
                .child(acts),
        )
        .into_element()
}

fn render_remote_lan_section(
    ui: Ui,
    snapshot: &Snapshot,
    status: &VirtualNetworkStatusDto,
    local_key: Option<VerifyingKeyId>,
    site_columns: Memo<u16>,
    p: UiPalette,
) -> View {
    // Collect active local offers (non-withdrawn) for share-active badge & green bar
    let local_active_offers: Vec<SubnetOfferDto> = local_key
        .map(|lk| {
            status
                .routes
                .iter()
                .flat_map(|r| r.offers.iter())
                .filter(|o| o.provider == lk && o.approval != SubnetOfferApproval::Withdrawn)
                .cloned()
                .collect()
        })
        .unwrap_or_default();

    let mut header_right = view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(6.0))
        .child(
            action_button_sm("+ 发布本机局域网", ButtonVariant::Secondary, p, move || {
                open_publish_subnet_sheet(ui)
            })
            .disabled(!status.can_manage_local || snapshot.virtual_network_stale),
        )
        .child(action_button_sm(
            "4via6 换算",
            ButtonVariant::Ghost,
            p,
            move || open_calc_4via6_sheet(ui, None),
        ));

    if let Some(first_local) = local_active_offers.first() {
        let prefix = first_local.prefix.clone();
        header_right = header_right.child(
            view()
                .flex_row()
                .items_center()
                .gap(px(5.0))
                .h(px(29.0))
                .px(px(10.0))
                .rounded(px(8.0))
                .bg(p.green_soft)
                .border_1()
                .border_color(p.green_border)
                .child(led_dot(6.0, p.green))
                .child(
                    text(format!("共享中 {prefix}"))
                        .font_family("Consolas, monospace")
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.green_ink),
                ),
        );
    }

    let mut sec = view()
        .flex_col()
        .gap(px(10.0))
        .child(section_head_row("远端局域网", header_right, p));

    if status.routes.is_empty() {
        sec = sec.child(
            apple_group_card(p)
                .px(px(16.0))
                .py(px(14.0))
                .child(
                    text("当前没有远端局域网路由。点击右上角「+ 发布本机局域网」可将本机局域网共享给其他成员。")
                        .text_size(px(12.5))
                        .text_color(p.text_3),
                ),
        );
    } else {
        let mut grid = view().grid().grid_cols(site_columns).gap(px(12.0));
        for route in &status.routes {
            grid = grid.child(subnet_site_card(
                ui,
                snapshot,
                status,
                route,
                local_key,
                p,
            ));
        }
        sec = sec.child(grid);
    }

    // Active local sharing green status bars
    for offer in local_active_offers {
        let offer_id = offer.offer_id;
        let can_manage = status.can_manage_local && !snapshot.virtual_network_stale;
        let mut acts = view().flex_row().items_center().gap(px(6.0));
        #[cfg(all(target_os = "android", feature = "host-runtime"))]
        {
            if !offer.provider_online && offer.approval == SubnetOfferApproval::Approved {
                let selection = snapshot.wifi_selection;
                acts = acts.child(
                    action_button_xs("重新确认 Wi-Fi", ButtonVariant::Secondary, p, move || {
                        ui.send(Action::ReconfirmSubnetRoute {
                            selection,
                            offer_id,
                        })
                    })
                    .disabled(snapshot.virtual_network_stale || selection.is_none()),
                );
            }
        }
        acts = acts.child(
            action_button_xs("停止", ButtonVariant::Secondary, p, move || {
                ui.send(Action::WithdrawSubnetRoute { offer_id })
            })
            .disabled(!can_manage),
        );
        sec = sec.child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .px(px(14.0))
                .py(px(9.0))
                .rounded(px(13.0))
                .bg(p.green_soft)
                .border_1()
                .border_color(p.green_border)
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(7.0))
                        .flex_1()
                        .min_w(px(180.0))
                        .child(led_dot(6.5, p.green))
                        .child(
                            text(format!("正在共享本机局域网 {}", offer.prefix))
                                .text_size(px(12.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.green_ink),
                        ),
                )
                .child(acts),
        );
    }

    sec
}

fn subnet_site_card(
    ui: Ui,
    snapshot: &Snapshot,
    status: &VirtualNetworkStatusDto,
    route: &SubnetRouteViewDto,
    local_key: Option<VerifyingKeyId>,
    p: UiPalette,
) -> AnyElement {
    let site_name = site_display_name(route);
    let label_extra = route
        .label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != route.route_id)
        .map(ToOwned::to_owned);
    let accepted = route.local_accepted;
    let route_id_toggle = route.route_id.clone();
    let route_id_calc = route.route_id.clone();
    let target_mode = preferred_accept_mode(route);

    let has_approved = route
        .offers
        .iter()
        .any(|o| o.approval == SubnetOfferApproval::Approved);
    let can_accept_now = (cfg!(target_os = "android") || status.supported)
        && status.can_manage_local
        && !snapshot.virtual_network_stale
        && (accepted || (has_approved && route.preflight(target_mode).is_available()));

    let primary_name = route
        .primary_provider
        .map(|id| device_short_label(&snapshot.devices, id))
        .or_else(|| {
            route
                .offers
                .first()
                .map(|o| device_short_label(&snapshot.devices, o.provider))
        });

    let backup_names: Vec<String> = route
        .offers
        .iter()
        .filter(|o| {
            o.approval == SubnetOfferApproval::Approved
                && route.primary_provider != Some(o.provider)
        })
        .map(|o| device_short_label(&snapshot.devices, o.provider))
        .collect();

    let local_offer = local_key.and_then(|lk| {
        route
            .offers
            .iter()
            .find(|o| o.provider == lk && o.approval != SubnetOfferApproval::Withdrawn)
            .cloned()
    });
    let revoke_offer = status.can_approve_routes.then(|| {
        route
            .offers
            .iter()
            .find(|o| {
                o.approval_action(true) == Some(SubnetApprovalAction::Revoke)
                    && Some(o.provider) != local_key
            })
            .cloned()
    }).flatten();

    let pending_offers: Vec<SubnetOfferDto> = route
        .offers
        .iter()
        .filter(|o| o.approval == SubnetOfferApproval::Pending)
        .cloned()
        .collect();

    let mut title_row = view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(6.0))
        .flex_1()
        .min_w(px(0.0))
        .child(
            text(route.route_id.clone())
                .text_size(px(14.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text_1),
        );
    if let Some(lbl) = label_extra {
        title_row = title_row.child(
            text(format!("· {lbl}"))
                .text_size(px(12.0))
                .text_color(p.text_2),
        );
    }
    title_row = title_row.child(
        view()
            .px(px(7.0))
            .py(px(1.5))
            .rounded(px(6.0))
            .bg(p.bg_subtle)
            .border_1()
            .border_color(p.border)
            .child(
                text(route.prefix.clone())
                    .font_family("Consolas, monospace")
                    .text_size(px(11.5))
                    .text_color(p.text_1),
            ),
    );
    if let Some(reason) = route.blocked_reason
        && !route.installed
    {
        title_row = title_row.child(badge(route_block_note(reason), Tone::Amber, p));
    }

    let mut meta_left = view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(6.0))
        .flex_1()
        .min_w(px(0.0));

    if let Some(primary) = primary_name {
        let mut exit_line = format!("主 {primary}");
        if !backup_names.is_empty() {
            exit_line.push_str(&format!(" · 备 {}", backup_names.join("、")));
        }
        meta_left = meta_left.child(
            text(exit_line)
                .text_size(px(12.0))
                .text_color(p.text_2),
        );
    }

    if accepted && !route.via6_prefix.is_empty() {
        let (purp_bg, purp_border, purp_ink) = purple_pill_colors(p);
        let via6_copy = route.via6_prefix.clone();
        meta_left = meta_left.child(
            button()
                .h(px(21.0))
                .px(px(7.0))
                .rounded(px(6.0))
                .bg(purp_bg)
                .border_1()
                .border_color(purp_border)
                .flex_row()
                .items_center()
                .gap(px(3.0))
                .on_press(move || {
                    set_clipboard(via6_copy.clone());
                    ui.show_toast(format!("已复制 4via6 前缀 {via6_copy}"));
                })
                .child(
                    text("需用 4via6")
                        .font_family("Consolas, monospace")
                        .text_size(px(10.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(purp_ink),
                )
                .child(icon_view(UiIcon::Copy, 10.0, purp_ink)),
        );
    }

    if local_offer.is_some() {
        meta_left = meta_left.child(badge("本机发布", Tone::Blue, p));
    }

    let mut meta_right = view().flex_row().flex_wrap().items_center().gap(px(5.0));

    if accepted && !route.via6_prefix.is_empty() {
        let (sb_bg, sb_border, sb_ink) = soft_blue_colors(p);
        meta_right = meta_right.child(
            button()
                .h(px(25.0))
                .px(px(8.0))
                .rounded(px(6.0))
                .bg(sb_bg)
                .border_1()
                .border_color(sb_border)
                .items_center()
                .justify_center()
                .on_press(move || open_calc_4via6_sheet(ui, Some(route_id_calc.clone())))
                .child(
                    text("换算访问地址 ↗")
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(sb_ink),
                ),
        );
    }

    if let Some(offer) = local_offer {
        let offer_id = offer.offer_id;
        meta_right = meta_right.child(
            action_button_xs("撤回", ButtonVariant::Danger, p, move || {
                ui.send(Action::WithdrawSubnetRoute { offer_id })
            })
            .disabled(!status.can_manage_local || snapshot.virtual_network_stale),
        );
    } else if let Some(offer) = revoke_offer {
        let offer_id = offer.offer_id;
        meta_right = meta_right.child(
            action_button_xs("吊销", ButtonVariant::Secondary, p, move || {
                ui.send(Action::RevokeSubnetRoute { offer_id })
            })
            .disabled(snapshot.virtual_network_stale),
        );
    }

    let mut card = view()
        .flex_col()
        .rounded(px(18.0))
        .bg(p.bg_card)
        .border_1()
        .border_color(p.border)
        .overflow_hidden()
        .child(
            view()
                .flex_col()
                .px(px(15.0))
                .py(px(13.0))
                .gap(px(9.0))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(10.0))
                        .child(title_row)
                        .child(ios_switch(
                            Some(SharedString::from(format!("接入 {site_name}"))),
                            move || accepted,
                            !can_accept_now,
                            false,
                            move |next| {
                                if next {
                                    ui.send(Action::AcceptSubnetRoute {
                                        route_id: route_id_toggle.clone(),
                                        mode: target_mode,
                                        preferred_provider: None,
                                    });
                                } else {
                                    ui.send(Action::UnacceptSubnetRoute {
                                        route_id: route_id_toggle.clone(),
                                    });
                                }
                            },
                            p,
                        )),
                )
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(meta_left)
                        .child(meta_right),
                ),
        );

    // Pending approval amber strips
    for offer in pending_offers {
        let provider_name = device_short_label(&snapshot.devices, offer.provider);
        let msg = if offer.backup_for_route_id.is_some() {
            format!("{provider_name} 申请作为「{site_name}」备用入口")
        } else {
            format!("{provider_name} 申请发布「{site_name}」({})", offer.prefix)
        };
        let offer_id = offer.offer_id;
        let target_route = offer.backup_for_route_id.clone();
        let can_approve = status.can_approve_routes && !snapshot.virtual_network_stale;

        card = card.child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .px(px(14.0))
                .py(px(8.0))
                .bg(p.amber_soft)
                .border_t_1()
                .border_t_color(p.amber_border)
                .child(
                    text(msg)
                        .flex_1()
                        .min_w(px(160.0))
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.amber_ink),
                )
                .child(can_approve.then(|| {
                    action_button_xs("批准", ButtonVariant::Primary, p, move || {
                        ui.send(Action::ApproveSubnetRoute {
                            offer_id,
                            route_id: target_route.clone(),
                            priority: None,
                        })
                    })
                })),
        );
    }

    card.into_element()
}

#[derive(Clone)]
enum AclRowEntry {
    VirtualIp {
        provider: VerifyingKeyId,
        peer: VerifyingKeyId,
        selector: VirtualNetworkSelectorDto,
        effect: VirtualNetworkRuleEffect,
    },
    Subnet {
        provider: VerifyingKeyId,
        route_id: String,
        peer: VerifyingKeyId,
        sub_prefix: Option<String>,
        selector: VirtualNetworkSelectorDto,
        effect: VirtualNetworkRuleEffect,
    },
}

impl AclRowEntry {
    fn effect(&self) -> VirtualNetworkRuleEffect {
        match self {
            Self::VirtualIp { effect, .. } | Self::Subnet { effect, .. } => *effect,
        }
    }

    fn peer(&self) -> VerifyingKeyId {
        match self {
            Self::VirtualIp { peer, .. } | Self::Subnet { peer, .. } => *peer,
        }
    }

    fn selector(&self) -> &VirtualNetworkSelectorDto {
        match self {
            Self::VirtualIp { selector, .. } | Self::Subnet { selector, .. } => selector,
        }
    }
}

fn render_acl_drawer(
    ui: Ui,
    snapshot: &Snapshot,
    status: &VirtualNetworkStatusDto,
    rules_open: Signal<bool>,
    acl_filter: Signal<String>,
    p: UiPalette,
) -> View {
    let acl_view = snapshot.acl_view();
    let selected_provider = acl_view.selected();
    let loaded_acl = acl_view.rules().cloned();
    let can_save_err = acl_view.can_save(selected_provider).err();
    let editable = can_save_err.is_none();
    let providers: Vec<(VerifyingKeyId, String)> = acl_view
        .providers()
        .map(|(id, d)| {
            let label = if d.own {
                format!("{} (本机)", local_device_name(snapshot))
            } else {
                device_short_label(&snapshot.devices, id)
            };
            (id, label)
        })
        .collect();

    let mut entries: Vec<AclRowEntry> = Vec::new();
    if let Some(acl) = &loaded_acl {
        for r in &acl.virtual_ip_rules {
            entries.push(AclRowEntry::VirtualIp {
                provider: r.provider,
                peer: r.peer,
                selector: r.selector.clone(),
                effect: r.effect,
            });
        }
        for r in &acl.subnet_rules {
            entries.push(AclRowEntry::Subnet {
                provider: r.provider,
                route_id: r.route_id.clone(),
                peer: r.peer,
                sub_prefix: r.sub_prefix.clone(),
                selector: r.selector.clone(),
                effect: r.effect,
            });
        }
    }
    // Sort Deny first (拒绝优先)
    entries.sort_by_key(|e| match e.effect() {
        VirtualNetworkRuleEffect::Deny => 0u8,
        VirtualNetworkRuleEffect::Allow => 1u8,
    });

    let deny_count = entries
        .iter()
        .filter(|e| e.effect() == VirtualNetworkRuleEffect::Deny)
        .count();
    let allow_count = entries
        .iter()
        .filter(|e| e.effect() == VirtualNetworkRuleEffect::Allow)
        .count();

    let stat_text = if loaded_acl.is_some() {
        format!("{deny_count} 拒绝 · {allow_count} 放行")
    } else {
        "点击展开查看".to_owned()
    };

    let is_open = rules_open.get();
    let acl_missing = loaded_acl.is_none();
    let toggle_expand = move || {
        let next = !rules_open.get_untracked();
        rules_open.set(next);
        if next && acl_missing {
            ui.send(Action::RefreshVirtualNetworkAcl {
                provider: selected_provider,
            });
        }
    };

    let (sb_bg, sb_border, sb_ink) = soft_blue_colors(p);

    let head = view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .min_h(px(46.0))
        .px(px(12.0))
        .py(px(6.0))
        .when(is_open, |v| v.bg(p.bg_subtle))
        .child(
            button()
                .flex_1()
                .min_w(px(200.0))
                .min_h(px(34.0))
                .px(px(6.0))
                .py(px(4.0))
                .rounded(px(10.0))
                .bg(Color::TRANSPARENT)
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(8.0))
                .hover(|s| s.bg(p.bg_hover))
                .on_press(toggle_expand)
                .child(icon_view(UiIcon::Shield, 15.0, p.text_2))
                .child(
                    text("私网访问规则")
                        .text_size(px(13.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_1),
                )
                .child(
                    text("默认拦截未放行流量 · 拒绝优先")
                        .text_size(px(11.5))
                        .text_color(p.text_3),
                )
                .child(
                    view()
                        .px(px(7.0))
                        .py(px(1.5))
                        .rounded_full()
                        .bg(if is_open { p.bg_card } else { p.bg_subtle })
                        .child(
                            text(stat_text)
                                .text_size(px(11.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_2),
                        ),
                ),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .flex_shrink_0()
                .child(
                    button()
                        .h(px(25.0))
                        .px(px(9.0))
                        .rounded(px(6.0))
                        .bg(sb_bg)
                        .border_1()
                        .border_color(sb_border)
                        .items_center()
                        .justify_center()
                        .on_press(move || open_add_rule_sheet(ui))
                        .child(
                            text("+ 添加规则")
                                .text_size(px(11.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(sb_ink),
                        ),
                )
                .child(action_button_xs(
                    if is_open { "收起 ▴" } else { "展开 ▾" },
                    ButtonVariant::Ghost,
                    p,
                    toggle_expand,
                )),
        );

    let mut drawer = apple_group_card(p).rounded(px(16.0)).child(head);

    if !is_open {
        return drawer;
    }

    // Provider selector & refresh bar
    if providers.len() > 1 && status.can_edit_remote_acl {
        let mut prov_row = view()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .px(px(14.0))
            .py(px(8.0))
            .border_t_1()
            .border_t_color(p.border);

        let mut pills = view()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(5.0))
            .child(
                text("规则所属设备：")
                    .text_size(px(11.5))
                    .text_color(p.text_3),
            );
        for (pid, plabel) in providers {
            let active = selected_provider == Some(pid);
            pills = pills.child(action_button_xs(
                plabel,
                if active {
                    ButtonVariant::Soft
                } else {
                    ButtonVariant::Ghost
                },
                p,
                move || {
                    acl_filter.set("all".to_owned());
                    ui.send(Action::RefreshVirtualNetworkAcl {
                        provider: Some(pid),
                    });
                },
            ));
        }
        prov_row = prov_row.child(pills).child(action_button_xs(
            "刷新规则",
            ButtonVariant::Ghost,
            p,
            move || {
                ui.send(Action::RefreshVirtualNetworkAcl {
                    provider: selected_provider,
                })
            },
        ));
        drawer = drawer.child(prov_row);
    }

    if let Some(reason) = can_save_err {
        drawer = drawer.child(
            view()
                .px(px(14.0))
                .py(px(8.0))
                .border_t_1()
                .border_t_color(p.border)
                .child(
                    text(reason)
                        .text_size(px(11.5))
                        .text_color(p.text_3),
                ),
        );
    }

    if loaded_acl.is_none() {
        return drawer.child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .px(px(14.0))
                .py(px(12.0))
                .border_t_1()
                .border_t_color(p.border)
                .child(
                    text("正在读取访问规则…")
                        .text_size(px(12.0))
                        .text_color(p.text_3),
                )
                .child(action_button_xs(
                    "重新读取",
                    ButtonVariant::Secondary,
                    p,
                    move || {
                        ui.send(Action::RefreshVirtualNetworkAcl {
                            provider: selected_provider,
                        })
                    },
                )),
        );
    }

    // Filter pills when > 5 rules
    let show_filter = entries.len() > 5;
    let active_filter = if show_filter {
        acl_filter.get()
    } else {
        "all".to_owned()
    };
    if show_filter {
        let mut peer_names: BTreeSet<String> = BTreeSet::new();
        for entry in &entries {
            peer_names.insert(device_short_label(&snapshot.devices, entry.peer()));
        }
        let mut bar = view()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(5.0))
            .px(px(14.0))
            .py(px(8.0))
            .border_t_1()
            .border_t_color(p.border)
            .child(action_button_xs(
                "全部",
                if active_filter == "all" {
                    ButtonVariant::Soft
                } else {
                    ButtonVariant::Ghost
                },
                p,
                move || acl_filter.set("all".to_owned()),
            ));
        for name in peer_names {
            let active = active_filter == name;
            let name_set = name.clone();
            bar = bar.child(action_button_xs(
                name,
                if active {
                    ButtonVariant::Soft
                } else {
                    ButtonVariant::Ghost
                },
                p,
                move || acl_filter.set(name_set.clone()),
            ));
        }
        drawer = drawer.child(bar);
    }

    let filtered: Vec<AclRowEntry> = entries
        .into_iter()
        .filter(|entry| {
            active_filter == "all"
                || device_short_label(&snapshot.devices, entry.peer()) == active_filter
        })
        .collect();

    if filtered.is_empty() {
        return drawer.child(
            view()
                .px(px(14.0))
                .py(px(14.0))
                .border_t_1()
                .border_t_color(p.border)
                .items_center()
                .child(
                    text("暂无规则 · 未放行流量默认拦截")
                        .text_size(px(12.5))
                        .text_color(p.text_3),
                ),
        );
    }

    let provider_display = selected_provider
        .map(|id| device_short_label(&snapshot.devices, id))
        .unwrap_or_else(|| local_device_name(snapshot));

    for entry in filtered {
        let is_allow = entry.effect() == VirtualNetworkRuleEffect::Allow;
        let src_name = device_short_label(&snapshot.devices, entry.peer());
        let dst_text = match &entry {
            AclRowEntry::VirtualIp { .. } => provider_display.clone(),
            AclRowEntry::Subnet {
                route_id,
                sub_prefix,
                ..
            } => {
                let route_label = status
                    .routes
                    .iter()
                    .find(|r| r.route_id == *route_id)
                    .map(site_display_name)
                    .unwrap_or_else(|| route_id.clone());
                match sub_prefix {
                    Some(sub) => format!("{route_label} ({sub})"),
                    None => route_label,
                }
            }
        };
        let scope_text = format_selector(entry.selector());
        let delete_entry = entry.clone();

        drawer = drawer.child(
            apple_list_row(p, true)
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(6.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .child(badge(
                            if is_allow { "放行" } else { "拒绝" },
                            if is_allow { Tone::Green } else { Tone::Red },
                            p,
                        ))
                        .child(
                            text(src_name)
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_1),
                        )
                        .child(
                            text("→")
                                .text_size(px(12.0))
                                .text_color(if is_allow { p.text_3 } else { p.red }),
                        )
                        .child(
                            text(dst_text)
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_1),
                        )
                        .child(
                            view()
                                .px(px(7.0))
                                .py(px(1.5))
                                .rounded(px(6.0))
                                .bg(p.bg_subtle)
                                .border_1()
                                .border_color(p.border)
                                .child(
                                    text(scope_text)
                                        .font_family("Consolas, monospace")
                                        .text_size(px(11.0))
                                        .text_color(p.text_2),
                                ),
                        ),
                )
                .child(
                    button()
                        .accessibility_label(Some(SharedString::from("删除此规则")))
                        .size(px(26.0))
                        .rounded_full()
                        .bg(p.bg_subtle)
                        .items_center()
                        .justify_center()
                        .disabled(!editable)
                        .hover(|s| s.bg(p.red_soft))
                        .on_press(move || match &delete_entry {
                            AclRowEntry::VirtualIp {
                                provider,
                                peer,
                                selector,
                                ..
                            } => {
                                ui.send(Action::SetVirtualIpRule {
                                    provider: Some(*provider),
                                    peers: vec![*peer],
                                    selector: selector.clone(),
                                    effect: None,
                                });
                            }
                            AclRowEntry::Subnet {
                                provider,
                                route_id,
                                peer,
                                sub_prefix,
                                selector,
                                ..
                            } => {
                                ui.send(Action::SetSubnetRule {
                                    provider: Some(*provider),
                                    route_id: route_id.clone(),
                                    peers: vec![*peer],
                                    sub_prefix: sub_prefix.clone(),
                                    selector: selector.clone(),
                                    effect: None,
                                });
                            }
                        })
                        .child(
                            text("×")
                                .text_size(px(13.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(if editable { p.text_2 } else { p.dot_offline }),
                        ),
                ),
        );
    }

    drawer
}

// ============================================================================
// Sheet 1: 私网网段设置 (render_net_config_sheet)
// ============================================================================

pub(crate) fn render_net_config_sheet(ui: Ui, p: UiPalette) -> AnyElement {
    let initial_pool_open = INITIAL_NET_CONFIG_POOL_OPEN.with(|slot| slot.replace(false));
    let (init_cidr, init_ula, init_overlap) = ui.state.with_untracked(|s| {
        s.virtual_network.as_ref().map_or_else(
            || ("100.64.0.0/10".to_owned(), String::new(), false),
            |vn| {
                (
                    vn.pool.ipv4_cidr.clone(),
                    vn.pool.ipv6_ula_cidr.clone(),
                    !vn.pool_overlay_warnings.is_empty(),
                )
            },
        )
    });
    let default_selected = if initial_pool_open && init_overlap {
        "10.220.0.0/16".to_owned()
    } else {
        init_cidr
    };

    let pool_open = signal(initial_pool_open);
    let selected_cidr = signal(default_selected);
    let custom_cidr = signal(String::new());
    let pending_confirm_cidr = signal(String::new());
    let confirm_step = signal(false);
    let ula_input = signal(init_ula);
    let error_msg = signal(Option::<String>::None);

    apple_sheet("私网网段设置", 480.0, None, move || ui.close_overlay(), p)
        .child(dynamic(move || {
            let snapshot = ui.state.get();
            let Some(status) = snapshot.virtual_network.clone() else {
                return empty_state(
                    "私网状态尚未就绪",
                    "请稍候等待虚拟私网配置同步完成。",
                    p,
                )
                .into_element();
            };

            let open = pool_open.get();
            let confirming = confirm_step.get();
            let can_manage = status.can_manage_pool && !snapshot.virtual_network_stale;
            let has_overlap = !status.pool_overlay_warnings.is_empty();
            let member_count = status.peers.len() + 1;
            let current_cidr = status.pool.ipv4_cidr.clone();

            let probe_badge = if has_overlap {
                badge("检测到网段重叠", Tone::Amber, p)
            } else if matches!(status.overlay_probe_state, OverlayProbeState::Unavailable { .. }) {
                badge("暂无法检测是否重叠", Tone::Amber, p)
            } else {
                badge("未检测到冲突", Tone::Green, p)
            };

            let desc_text = if matches!(
                status.overlay_probe_state,
                OverlayProbeState::Unavailable { .. }
            ) {
                "当前环境暂无法检测是否与本机其他虚拟网重叠".to_owned()
            } else {
                format!(
                    "全网设备共享同一虚拟网段（MTU {}），由网络管理员统一变更",
                    status.mtu
                )
            };

            let mut pool_card = apple_group_card(p).child(
                apple_list_row(p, false)
                    .child(
                        view()
                            .flex_col()
                            .gap(px(3.0))
                            .flex_1()
                            .min_w(px(0.0))
                            .child(
                                view()
                                    .flex_row()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        text(current_cidr.clone())
                                            .font_family("Consolas, monospace")
                                            .text_size(px(14.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.text_1),
                                    )
                                    .child(probe_badge),
                            )
                            .child(
                                text(desc_text)
                                    .text_size(px(11.5))
                                    .text_color(p.text_3),
                            ),
                    )
                    .child((!open && status.can_manage_pool).then(|| {
                        action_button_sm("更换网段…", ButtonVariant::Secondary, p, move || {
                            error_msg.set(None);
                            confirm_step.set(false);
                            pool_open.set(true);
                        })
                    })),
            );

            if !status.can_manage_pool {
                pool_card = pool_card.child(apple_list_row(p, true).child(
                    text("当前账号为普通成员，仅网络管理员可变更全网私网网段与 ULA 前缀。")
                        .text_size(px(11.5))
                        .text_color(p.text_3),
                ));
            }

            if open {
                for (preset_cidr, preset_desc) in POOL_PRESETS {
                    pool_card = pool_card.child(
                        button()
                            .w_full()
                            .bg(Color::TRANSPARENT)
                            .hover(|s| s.bg(p.bg_hover))
                            .on_press(move || {
                                error_msg.set(None);
                                confirm_step.set(false);
                                custom_cidr.set(String::new());
                                selected_cidr.set(preset_cidr.to_owned());
                            })
                            .child(
                                apple_list_row(p, true)
                                    .w_full()
                                    .child(
                                        view()
                                            .flex_col()
                                            .items_start()
                                            .gap(px(2.0))
                                            .flex_1()
                                            .min_w(px(0.0))
                                            .child(
                                                text(preset_cidr)
                                                    .font_family("Consolas, monospace")
                                                    .text_size(px(13.0))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(p.text_1),
                                            )
                                            .child(
                                                text(preset_desc)
                                                    .text_size(px(11.5))
                                                    .text_color(p.text_3),
                                            ),
                                    )
                                    .child(dynamic(move || {
                                        let is_checked = custom_cidr
                                            .with(|v| v.trim().is_empty())
                                            && selected_cidr.with(|s| s == preset_cidr);
                                        view()
                                            .size(px(20.0))
                                            .rounded_full()
                                            .border_1()
                                            .border_color(if is_checked {
                                                p.accent
                                            } else {
                                                p.border_strong
                                            })
                                            .bg(if is_checked {
                                                p.accent
                                            } else {
                                                Color::TRANSPARENT
                                            })
                                            .items_center()
                                            .justify_center()
                                            .child(is_checked.then(|| {
                                                text("✓")
                                                    .text_size(px(11.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(p.on_accent)
                                            }))
                                    })),
                            ),
                    );
                }

                // Custom CIDR input row (unsubscribed in outer dynamic to preserve typing focus)
                pool_card = pool_card.child(
                    apple_list_row(p, true)
                        .flex_col()
                        .items_stretch()
                        .gap(px(6.0))
                        .child(
                            text("自定义 IPv4 网段（可选）")
                                .text_size(px(12.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_2),
                        )
                        .child(
                            styled_input(p)
                                .label("自定义 IPv4 网段")
                                .placeholder("例如 10.233.0.0/16（留空使用上方所选候选）")
                                .value(move || custom_cidr.get())
                                .on_change(move |v: &str| {
                                    if error_msg.with_untracked(Option::is_some) {
                                        error_msg.set(None);
                                    }
                                    if confirm_step.get_untracked() {
                                        confirm_step.set(false);
                                    }
                                    custom_cidr.set(v.to_owned());
                                }),
                        ),
                );
            }

            let mut body = view().flex_col().gap(px(12.0)).child(pool_card);

            for w in &status.pool_overlay_warnings {
                body = body.child(inline_note(format!("网段冲突提醒：{w}"), Tone::Amber, p));
            }

            body = body.child(dynamic(move || {
                error_msg.get().map(|err| inline_note(err, Tone::Red, p))
            }));

            if open {
                if confirming {
                    let effective_cidr = pending_confirm_cidr.get();
                    let cidr_apply = effective_cidr.clone();
                    body = body
                        .child(inline_note(
                            format!(
                                "二次确认 · 切换至 {effective_cidr}：全网 {member_count} 台设备的虚拟 IPv4 将重新分配，私网连接会短暂中断 2–5 秒（日常文件、剪贴板与串流不受影响）。确认执行吗？"
                            ),
                            Tone::Red,
                            p,
                        ))
                        .child(
                            view()
                                .flex_row()
                                .gap(px(8.0))
                                .child(
                                    action_button(
                                        "返回重选",
                                        ButtonVariant::Secondary,
                                        true,
                                        move || confirm_step.set(false),
                                        p,
                                    )
                                    .flex_1(),
                                )
                                .child(
                                    action_button(
                                        "确认更换网段",
                                        ButtonVariant::Primary,
                                        can_manage,
                                        move || {
                                            ui.send(Action::SetVirtualNetworkPool {
                                                ipv4_cidr: cidr_apply.clone(),
                                                ipv6_ula: None,
                                            });
                                            ui.show_toast(format!(
                                                "已提交网段变更：{cidr_apply}"
                                            ));
                                            ui.close_overlay();
                                        },
                                        p,
                                    )
                                    .flex_1(),
                                ),
                        );
                } else {
                    body = body.child(
                        view()
                            .flex_row()
                            .gap(px(8.0))
                            .child(action_button(
                                "取消",
                                ButtonVariant::Secondary,
                                true,
                                move || {
                                    error_msg.set(None);
                                    pool_open.set(false);
                                },
                                p,
                            ))
                            .child(
                                action_button(
                                    "下一步：确认更换网段影响",
                                    ButtonVariant::Primary,
                                    can_manage,
                                    move || {
                                        let custom = custom_cidr.get_untracked();
                                        let effective = if custom.trim().is_empty() {
                                            selected_cidr.get_untracked()
                                        } else {
                                            custom.trim().to_owned()
                                        };
                                        if !valid_ipv4_cidr(&effective) {
                                            error_msg.set(Some(
                                                "请输入有效的 IPv4 CIDR（例如 10.220.0.0/16）。"
                                                    .to_owned(),
                                            ));
                                            return;
                                        }
                                        error_msg.set(None);
                                        pending_confirm_cidr.set(effective);
                                        confirm_step.set(true);
                                    },
                                    p,
                                )
                                .flex_1(),
                            ),
                    );
                }
            } else {
                // IPv6 ULA editor + real subnet overlap avoidance rows
                let current_v4_for_ula = current_cidr.clone();
                let mut ula_card = apple_group_card(p).child(
                    apple_list_row(p, false)
                        .flex_col()
                        .items_stretch()
                        .gap(px(8.0))
                        .child(
                            view()
                                .flex_col()
                                .gap(px(2.0))
                                .child(
                                    text("IPv6 ULA 私网前缀")
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.text_1),
                                )
                                .child(
                                    text("全局唯一 /48 前缀，支撑 4via6 跨局域网无冲突访问")
                                        .text_size(px(11.5))
                                        .text_color(p.text_3),
                                ),
                        )
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .child(
                                    view().flex_1().min_w(px(0.0)).child(
                                        styled_input(p)
                                            .label("IPv6 ULA 私网前缀")
                                            .placeholder("fd7a:1b2c:3d4e::/48")
                                            .value(move || ula_input.get())
                                            .on_change(move |v: &str| {
                                                if error_msg.with_untracked(Option::is_some) {
                                                    error_msg.set(None);
                                                }
                                                ula_input.set(v.to_owned());
                                            }),
                                    ),
                                )
                                .child(
                                    action_button_sm("保存", ButtonVariant::Secondary, p, move || {
                                        let val = ula_input.get_untracked().trim().to_owned();
                                        if !valid_ipv6_ula_48(&val) {
                                            error_msg.set(Some(
                                                "请输入有效的 IPv6 ULA /48 前缀（如 fd7a:1b2c:3d4e::/48）。"
                                                    .to_owned(),
                                            ));
                                            return;
                                        }
                                        error_msg.set(None);
                                        ui.send(Action::SetVirtualNetworkPool {
                                            ipv4_cidr: current_v4_for_ula.clone(),
                                            ipv6_ula: Some(val.clone()),
                                        });
                                        ui.show_toast(format!("已提交 IPv6 ULA 前缀：{val}"));
                                    })
                                    .disabled(!can_manage),
                                ),
                        ),
                );

                // Real subnet conflict avoidance items derived from overlapping_local_subnets
                for route in &status.routes {
                    if !route.overlapping_local_subnets.is_empty() {
                        let site_name = site_display_name(route);
                        let overlaps = route.overlapping_local_subnets.join("、");
                        ula_card = ula_card.child(
                            apple_list_row(p, true)
                                .child(
                                    view()
                                        .flex_col()
                                        .gap(px(2.0))
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .child(
                                            text(format!("子网冲突自动避让 · {}", route.prefix))
                                                .text_size(px(12.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(p.text_1),
                                        )
                                        .child(
                                            text(format!(
                                                "与本机物理网段 {overlaps} 重叠（站点「{site_name}」）· 可通过 4via6 隔离访问"
                                            ))
                                            .text_size(px(11.5))
                                            .text_color(p.text_3),
                                        ),
                                )
                                .child(badge("已隔离", Tone::Green, p)),
                        );
                    }
                }

                body = body.child(ula_card).child(
                    action_button("完成", ButtonVariant::Primary, true, move || ui.close_overlay(), p)
                        .w_full(),
                );
            }

            body.into_element()
        }))
        .into_element()
}

// ============================================================================
// Sheet 2: 发布本机局域网 (render_publish_subnet_sheet)
// ============================================================================

pub(crate) fn render_publish_subnet_sheet(ui: Ui, p: UiPalette) -> AnyElement {
    let (init_cidr, init_route_id) = ui.state.with_untracked(|s| {
        let Some(vn) = s.virtual_network.as_ref() else {
            return (String::new(), String::new());
        };
        let first_v4 = vn
            .local_physical_subnets
            .iter()
            .find(|c| valid_ipv4_cidr(c))
            .cloned()
            .unwrap_or_default();
        let first_route = vn
            .routes
            .first()
            .map(|r| r.route_id.clone())
            .unwrap_or_default();
        (first_v4, first_route)
    });

    let mode_backup = signal(false);
    let label = signal(String::new());
    let cidr = signal(init_cidr);
    let backup_route_id = signal(init_route_id);
    let error_msg = signal(Option::<String>::None);

    apple_sheet("发布本机局域网", 480.0, None, move || ui.close_overlay(), p)
        .child(
            text("把本机所在的局域网共享给其他成员访问（如路由器、NAS 或打印机）；需要管理员批准后生效，且随时可撤回。")
                .text_size(px(12.5))
                .text_color(p.text_2),
        )
        .child(dynamic(move || {
            let is_backup = mode_backup.get();
            apple_seg_bar(p)
                .child(apple_seg_item(
                    "发布新局域网",
                    !is_backup,
                    move || {
                        error_msg.set(None);
                        mode_backup.set(false);
                    },
                    p,
                ))
                .child(apple_seg_item(
                    "作为现有站点备用出口",
                    is_backup,
                    move || {
                        error_msg.set(None);
                        mode_backup.set(true);
                    },
                    p,
                ))
        }))
        .child(dynamic(move || {
            let snapshot = ui.state.get();
            let Some(status) = snapshot.virtual_network.clone() else {
                return empty_state("私网状态尚未就绪", "请稍后再试。", p).into_element();
            };

            let is_backup = mode_backup.get();
            let physical_v4: Vec<String> = status
                .local_physical_subnets
                .iter()
                .filter(|c| valid_ipv4_cidr(c))
                .cloned()
                .collect();

            let mut form_wrap = view().flex_col().gap(px(10.0));

            if !physical_v4.is_empty() && !is_backup {
                let mut quick = view()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        text("检测到的本机局域网：")
                            .text_size(px(11.5))
                            .text_color(p.text_3),
                    );
                for sub in physical_v4 {
                    let sub_set = sub.clone();
                    quick = quick.child(action_button_xs(
                        sub,
                        ButtonVariant::Secondary,
                        p,
                        move || {
                            error_msg.set(None);
                            cidr.set(sub_set.clone());
                        },
                    ));
                }
                form_wrap = form_wrap.child(quick);
            }

            let mut card = apple_group_card(p);
            if !is_backup {
                card = card
                    .child(
                        apple_list_row(p, false)
                            .flex_col()
                            .items_stretch()
                            .gap(px(6.0))
                            .child(
                                text("站点说明（可选）")
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_1),
                            )
                            .child(
                                styled_input(p)
                                    .label("站点说明")
                                    .placeholder("例如 家里局域网 / 工作室")
                                    .value(move || label.get())
                                    .on_change(move |v: &str| label.set(v.to_owned())),
                            ),
                    )
                    .child(
                        apple_list_row(p, true)
                            .flex_col()
                            .items_stretch()
                            .gap(px(6.0))
                            .child(
                                text("局域网段 (IPv4 CIDR)")
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_1),
                            )
                            .child(
                                styled_input(p)
                                    .label("局域网段 CIDR")
                                    .placeholder("例如 192.168.1.0/24")
                                    .value(move || cidr.get())
                                    .on_change(move |v: &str| {
                                        if error_msg.with_untracked(Option::is_some) {
                                            error_msg.set(None);
                                        }
                                        cidr.set(v.to_owned());
                                    }),
                            ),
                    );
            } else {
                let selected_id = backup_route_id.get();
                if status.routes.is_empty() {
                    card = card.child(apple_list_row(p, false).child(
                        text("当前网络还没有已发布的站点，请先切换为「发布新局域网」。")
                            .text_size(px(12.0))
                            .text_color(p.text_3),
                    ));
                } else {
                    let mut picker = view().flex_row().flex_wrap().gap(px(6.0));
                    for route in &status.routes {
                        let active = selected_id == route.route_id;
                        let rid = route.route_id.clone();
                        let prefix = route.prefix.clone();
                        let title = format!("{} ({})", site_display_name(route), route.prefix);
                        picker = picker.child(action_button_xs(
                            title,
                            if active {
                                ButtonVariant::Primary
                            } else {
                                ButtonVariant::Secondary
                            },
                            p,
                            move || {
                                error_msg.set(None);
                                backup_route_id.set(rid.clone());
                                cidr.set(prefix.clone());
                            },
                        ));
                    }
                    card = card
                        .child(
                            apple_list_row(p, false)
                                .flex_col()
                                .items_stretch()
                                .gap(px(6.0))
                                .child(
                                    text("选择要作为热备出口的目标站点")
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.text_1),
                                )
                                .child(picker),
                        )
                        .child(
                            apple_list_row(p, true)
                                .flex_col()
                                .items_stretch()
                                .gap(px(6.0))
                                .child(
                                    text("对应局域网段 (CIDR)")
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.text_1),
                                )
                                .child(
                                    styled_input(p)
                                        .label("对应局域网段 CIDR")
                                        .placeholder("与目标站点一致的 IPv4 CIDR")
                                        .value(move || cidr.get())
                                        .on_change(move |v: &str| {
                                            if error_msg.with_untracked(Option::is_some) {
                                                error_msg.set(None);
                                            }
                                            cidr.set(v.to_owned());
                                        }),
                                ),
                        );
                }
            }

            form_wrap = form_wrap
                .child(card)
                .child(inline_note(
                    "4via6 自动标注：发布后系统自动为站点分配唯一 4via6 /96 前缀，即使其他成员本地存在相同网段也能零冲突访问。",
                    Tone::Blue,
                    p,
                ))
                .child(dynamic(move || {
                    error_msg.get().map(|err| inline_note(err, Tone::Red, p))
                }));

            let can_submit = status.can_manage_local
                && !snapshot.virtual_network_stale
                && (!is_backup || !status.routes.is_empty());

            form_wrap = form_wrap.child(
                action_button(
                    if is_backup {
                        "提交备用出口申请"
                    } else {
                        "发布此局域网"
                    },
                    ButtonVariant::Primary,
                    can_submit,
                    move || {
                        let cidr_val = cidr.get_untracked().trim().to_owned();
                        if !valid_ipv4_cidr(&cidr_val) {
                            error_msg.set(Some(
                                "请输入合法的 IPv4 网段（例如 192.168.1.0/24）。".to_owned(),
                            ));
                            return;
                        }
                        let backup_for = if is_backup {
                            let id = backup_route_id.get_untracked().trim().to_owned();
                            if id.is_empty() {
                                error_msg.set(Some("请选择要关联的目标站点。".to_owned()));
                                return;
                            }
                            Some(id)
                        } else {
                            None
                        };
                        let label_opt = if is_backup {
                            None
                        } else {
                            let trimmed = label.get_untracked().trim().to_owned();
                            (!trimmed.is_empty()).then_some(trimmed)
                        };
                        error_msg.set(None);
                        ui.send(Action::AdvertiseSubnetRoute {
                            #[cfg(all(feature = "host-runtime", target_os = "android"))]
                            selection: ui.state.with_untracked(|s| s.wifi_selection),
                            cidr: cidr_val.clone(),
                            label: label_opt,
                            backup_for,
                        });
                        ui.show_toast(format!("已提交局域网路由：{cidr_val}"));
                        ui.close_overlay();
                    },
                    p,
                )
                .w_full(),
            );

            form_wrap.into_element()
        }))
        .into_element()
}

// ============================================================================
// Sheet 3: 4via6 地址换算器 (render_calc_4via6_sheet)
// ============================================================================

pub(crate) fn render_calc_4via6_sheet(ui: Ui, p: UiPalette) -> AnyElement {
    let requested_site = INITIAL_CALC_SITE_ID.with(|slot| slot.borrow_mut().take());
    let (init_site_id, init_ip, init_manual_prefix) = ui.state.with_untracked(|s| {
        let Some(vn) = s.virtual_network.as_ref() else {
            return (
                String::new(),
                "192.168.1.100".to_owned(),
                "fd7a:1b2c:3d4e:4601::/96".to_owned(),
            );
        };
        let picked = requested_site
            .as_deref()
            .and_then(|id| vn.routes.iter().find(|r| r.route_id == id))
            .or_else(|| vn.routes.iter().find(|r| !r.via6_prefix.is_empty()))
            .or_else(|| vn.routes.first());
        if let Some(route) = picked {
            (
                route.route_id.clone(),
                default_ip_for_cidr(&route.prefix),
                route.via6_prefix.clone(),
            )
        } else {
            let fallback_prefix = vn
                .pool
                .ipv6_ula_cidr
                .split_once("::/48")
                .map(|(head, _)| format!("{head}:4601::/96"))
                .unwrap_or_else(|| "fd7a:1b2c:3d4e:4601::/96".to_owned());
            (String::new(), "192.168.1.100".to_owned(), fallback_prefix)
        }
    });

    let selected_site_id = signal(init_site_id);
    let ip_input = signal(init_ip);
    let manual_prefix = signal(init_manual_prefix);

    apple_sheet(
        "换算跨网段地址（4via6）",
        480.0,
        None,
        move || ui.close_overlay(),
        p,
    )
    .child(dynamic(move || {
        let routes: Vec<SubnetRouteViewDto> = ui.state.with(|s| {
            s.virtual_network
                .as_ref()
                .map(|vn| {
                    vn.routes
                        .iter()
                        .filter(|r| !r.via6_prefix.is_empty())
                        .cloned()
                        .collect()
                })
                .unwrap_or_default()
        });
        if routes.is_empty() {
            return view()
                .flex_col()
                .gap(px(6.0))
                .child(
                    text("手动指定 4via6 /96 前缀")
                        .text_size(px(12.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_2),
                )
                .child(
                    styled_input(p)
                        .label("4via6 /96 前缀")
                        .placeholder("例如 fd7a:1b2c:3d4e:4601::/96")
                        .value(move || manual_prefix.get())
                        .on_change(move |v: &str| manual_prefix.set(v.to_owned())),
                )
                .into_element();
        }

        let current_id = selected_site_id.get();
        let active_id = routes
            .iter()
            .find(|r| r.route_id == current_id)
            .map(|r| r.route_id.clone())
            .unwrap_or_else(|| routes[0].route_id.clone());

        let mut pills = view().flex_row().flex_wrap().gap(px(6.0));
        for route in routes {
            let active = route.route_id == active_id;
            let rid = route.route_id.clone();
            let prefix_cidr = route.prefix.clone();
            let title = format!("{} · {}", site_display_name(&route), route.prefix);
            pills = pills.child(action_button_xs(
                title,
                if active {
                    ButtonVariant::Primary
                } else {
                    ButtonVariant::Secondary
                },
                p,
                move || {
                    selected_site_id.set(rid.clone());
                    ip_input.set(default_ip_for_cidr(&prefix_cidr));
                },
            ));
        }

        view()
            .flex_col()
            .gap(px(6.0))
            .child(
                text("目标远端局域网")
                    .text_size(px(12.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.text_2),
            )
            .child(pills)
            .into_element()
    }))
    .child(
        apple_group_card(p)
            .p(px(14.0))
            .gap(px(10.0))
            .child(
                view()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        view()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap(px(6.0))
                            .child(
                                text("输入局域网 IPv4")
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text_2),
                            )
                            .child(dynamic(move || {
                                let prefix = ui.state.with(|s| {
                                    let sid = selected_site_id.get();
                                    s.virtual_network
                                        .as_ref()
                                        .and_then(|vn| {
                                            vn.routes
                                                .iter()
                                                .find(|r| r.route_id == sid && !r.via6_prefix.is_empty())
                                                .or_else(|| {
                                                    vn.routes.iter().find(|r| !r.via6_prefix.is_empty())
                                                })
                                                .map(|r| r.via6_prefix.clone())
                                        })
                                        .unwrap_or_else(|| manual_prefix.get())
                                });
                                text(prefix)
                                    .font_family("Consolas, monospace")
                                    .text_size(px(10.5))
                                    .text_color(p.text_3)
                            })),
                    )
                    .child(
                        styled_input(p)
                            .label("局域网 IPv4 地址")
                            .placeholder("例如 192.168.1.100")
                            .value(move || ip_input.get())
                            .on_change(move |v: &str| ip_input.set(v.to_owned())),
                    ),
            )
            .child(dynamic(move || {
                let cidr_opt = ui.state.with(|s| {
                    let sid = selected_site_id.get();
                    s.virtual_network.as_ref().and_then(|vn| {
                        vn.routes
                            .iter()
                            .find(|r| r.route_id == sid && !r.via6_prefix.is_empty())
                            .or_else(|| vn.routes.iter().find(|r| !r.via6_prefix.is_empty()))
                            .map(|r| r.prefix.clone())
                    })
                });
                let shortcuts = cidr_opt
                    .as_deref()
                    .map(site_shortcuts)
                    .unwrap_or_else(|| site_shortcuts("192.168.1.0/24"));
                if shortcuts.is_empty() {
                    return None;
                }
                let mut row = view().flex_row().flex_wrap().gap(px(6.0));
                for (lbl, ip) in shortcuts {
                    let ip_fill = ip.clone();
                    row = row.child(action_button_xs(
                        lbl,
                        ButtonVariant::Secondary,
                        p,
                        move || ip_input.set(ip_fill.clone()),
                    ));
                }
                Some(
                    view()
                        .flex_col()
                        .gap(px(5.0))
                        .child(
                            text("常用尾段快捷填入：")
                                .text_size(px(11.0))
                                .text_color(p.text_3),
                        )
                        .child(row),
                )
            }))
            .child(dynamic(move || {
                let (prefix, site_cidr) = ui.state.with(|s| {
                    let sid = selected_site_id.get();
                    s.virtual_network
                        .as_ref()
                        .and_then(|vn| {
                            vn.routes
                                .iter()
                                .find(|r| r.route_id == sid && !r.via6_prefix.is_empty())
                                .or_else(|| vn.routes.iter().find(|r| !r.via6_prefix.is_empty()))
                                .map(|r| (r.via6_prefix.clone(), Some(r.prefix.clone())))
                        })
                        .unwrap_or_else(|| (manual_prefix.get(), None))
                });
                let raw_ip = ip_input.get();
                match calc_4via6(&prefix, site_cidr.as_deref(), &raw_ip) {
                    Err(err) => view()
                        .p(px(12.0))
                        .rounded(px(10.0))
                        .bg(p.amber_soft)
                        .border_1()
                        .border_color(p.amber_border)
                        .child(
                            text(err)
                                .text_size(px(12.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.amber_ink),
                        )
                        .into_element(),
                    Ok(res) => {
                        let is_warn = res.warn.is_some();
                        let v6_copy = res.ipv6.clone();
                        let http_copy = res.http_url.clone();
                        let ping_copy = res.ping_cmd.clone();
                        view()
                            .flex_col()
                            .gap(px(8.0))
                            .p(px(12.0))
                            .rounded(px(10.0))
                            .bg(if is_warn { p.amber_soft } else { p.bg_subtle })
                            .border_1()
                            .border_color(if is_warn { p.amber_border } else { p.border })
                            .child(
                                text(res.ipv6)
                                    .font_family("Consolas, monospace")
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text_1),
                            )
                            .child(res.warn.map(|w| {
                                text(w).text_size(px(11.0)).text_color(p.amber_ink)
                            }))
                            .child(
                                view()
                                    .flex_row()
                                    .flex_wrap()
                                    .gap(px(6.0))
                                    .child(action_button_xs(
                                        "复制 IPv6",
                                        ButtonVariant::Primary,
                                        p,
                                        move || {
                                            set_clipboard(v6_copy.clone());
                                            ui.show_toast(format!("已复制 4via6 地址 {v6_copy}"));
                                        },
                                    ))
                                    .child(action_button_xs(
                                        "复制 http://[…]",
                                        ButtonVariant::Secondary,
                                        p,
                                        move || {
                                            set_clipboard(http_copy.clone());
                                            ui.show_toast(format!("已复制 {http_copy}"));
                                        },
                                    ))
                                    .child(action_button_xs(
                                        "复制 ping -6",
                                        ButtonVariant::Secondary,
                                        p,
                                        move || {
                                            set_clipboard(ping_copy.clone());
                                            ui.show_toast(format!("已复制命令：{ping_copy}"));
                                        },
                                    )),
                            )
                            .into_element()
                    }
                }
            })),
    )
    .into_element()
}

// ============================================================================
// Sheet 4: 添加访问规则 (render_add_rule_sheet)
// ============================================================================

pub(crate) fn render_add_rule_sheet(ui: Ui, p: UiPalette) -> AnyElement {
    let init_provider = ui.state.with_untracked(|s| {
        s.acl_view()
            .selected()
            .or_else(|| local_provider_key(s))
    });

    let provider_sig = signal(init_provider);
    let effect_sig = signal(VirtualNetworkRuleEffect::Allow);
    let selected_peer = signal(Option::<VerifyingKeyId>::None);
    let target_route = signal(Option::<String>::None);
    let sub_prefix = signal(String::new());
    let proto_sig = signal(Option::<VirtualNetworkProto>::None);
    let ports_sig = signal(String::new());
    let selected_tpl = signal(Option::<usize>::None);
    let error_msg = signal(Option::<String>::None);

    apple_sheet("添加访问规则", 480.0, None, move || ui.close_overlay(), p)
        .child(dynamic(move || {
            let snapshot = ui.state.get();
            let Some(status) = snapshot.virtual_network.clone() else {
                return empty_state("私网状态尚未就绪", "请稍后再试。", p).into_element();
            };

            let acl_view = snapshot.acl_view();
            let active_provider = provider_sig
                .get()
                .or_else(|| acl_view.selected())
                .or_else(|| local_provider_key(&snapshot));
            let providers: Vec<(VerifyingKeyId, String)> = acl_view
                .providers()
                .map(|(id, d)| {
                    let lbl = if d.own {
                        format!("{} (本机)", local_device_name(&snapshot))
                    } else {
                        device_short_label(&snapshot.devices, id)
                    };
                    (id, lbl)
                })
                .collect();

            let source_candidates: Vec<(VerifyingKeyId, String)> = providers
                .iter()
                .filter(|(id, _)| Some(*id) != active_provider)
                .cloned()
                .collect();

            let is_allow = effect_sig.get() == VirtualNetworkRuleEffect::Allow;
            let active_peer = selected_peer.get();
            let active_route = target_route.get();
            let active_proto = proto_sig.get();

            // 1. Quick Scenario Templates (isolated dynamic so typing in ports never blurs input)
            let templates_section = dynamic(move || {
                let active_tpl = selected_tpl.get();
                let mut tpl_row = view().flex_row().flex_wrap().gap(px(8.0));
                for (idx, (title, meta, _desc, ports_spec)) in ACL_TEMPLATES.iter().enumerate() {
                    let picked = active_tpl == Some(idx);
                    tpl_row = tpl_row.child(
                        button()
                            .flex_1()
                            .min_w(px(120.0))
                            .flex_col()
                            .items_start()
                            .gap(px(2.0))
                            .p(px(10.0))
                            .rounded(px(12.0))
                            .bg(if picked { p.accent_soft } else { p.bg_card })
                            .border_1()
                            .border_color(if picked { p.accent } else { p.border })
                            .on_press(move || {
                                error_msg.set(None);
                                selected_tpl.set(Some(idx));
                                proto_sig.set(Some(VirtualNetworkProto::Tcp));
                                ports_sig.set((*ports_spec).to_owned());
                            })
                            .child(
                                text(*title)
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(if picked { p.accent_ink } else { p.text_1 }),
                            )
                            .child(
                                text(*meta)
                                    .font_family("Consolas, monospace")
                                    .text_size(px(10.5))
                                    .text_color(p.text_3),
                            ),
                    );
                }
                view()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        text("常用端口模板")
                            .text_size(px(12.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text_2),
                    )
                    .child(tpl_row)
                    .child(active_tpl.map(|idx| {
                        let (_, _, desc, _) = ACL_TEMPLATES[idx];
                        text(desc).text_size(px(11.5)).text_color(p.text_3)
                    }))
            });

            let mut body = view()
                .flex_col()
                .gap(px(12.0))
                .child(templates_section)
                .child(
                    apple_seg_bar(p)
                        .child(apple_seg_item(
                            "允许",
                            is_allow,
                            move || effect_sig.set(VirtualNetworkRuleEffect::Allow),
                            p,
                        ))
                        .child(apple_seg_item(
                            "拒绝（优先）",
                            !is_allow,
                            move || effect_sig.set(VirtualNetworkRuleEffect::Deny),
                            p,
                        )),
                );

            let mut card = apple_group_card(p);
            let mut has_prev_row = false;

            // Provider picker (when admin can edit remote ACL and > 1 devices)
            if status.can_edit_remote_acl && providers.len() > 1 {
                let mut prov_chips = view().flex_row().flex_wrap().gap(px(6.0));
                for (pid, plabel) in &providers {
                    let active = active_provider == Some(*pid);
                    let pid_val = *pid;
                    prov_chips = prov_chips.child(action_button_xs(
                        plabel,
                        if active {
                            ButtonVariant::Primary
                        } else {
                            ButtonVariant::Secondary
                        },
                        p,
                        move || {
                            error_msg.set(None);
                            provider_sig.set(Some(pid_val));
                            if selected_peer.get_untracked() == Some(pid_val) {
                                selected_peer.set(None);
                            }
                            ui.send(Action::RefreshVirtualNetworkAcl {
                                provider: Some(pid_val),
                            });
                        },
                    ));
                }
                card = card.child(
                    apple_list_row(p, has_prev_row)
                        .flex_col()
                        .items_stretch()
                        .gap(px(6.0))
                        .child(
                            text("提供方（规则生效设备）")
                                .text_size(px(12.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_1),
                        )
                        .child(prov_chips),
                );
                has_prev_row = true;
            }

            // Source member chip picker
            let mut src_chips = view()
                .flex_row()
                .flex_wrap()
                .gap(px(6.0))
                .child(action_button_xs(
                    "全部其他成员",
                    if active_peer.is_none() {
                        ButtonVariant::Primary
                    } else {
                        ButtonVariant::Secondary
                    },
                    p,
                    move || {
                        error_msg.set(None);
                        selected_peer.set(None);
                    },
                ));
            for (cid, clabel) in &source_candidates {
                let active = active_peer == Some(*cid);
                let cid_val = *cid;
                src_chips = src_chips.child(action_button_xs(
                    clabel,
                    if active {
                        ButtonVariant::Primary
                    } else {
                        ButtonVariant::Secondary
                    },
                    p,
                    move || {
                        error_msg.set(None);
                        selected_peer.set(Some(cid_val));
                    },
                ));
            }
            card = card.child(
                apple_list_row(p, has_prev_row)
                    .flex_col()
                    .items_stretch()
                    .gap(px(6.0))
                    .child(
                        text("来源成员")
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_1),
                    )
                    .child(src_chips),
            );

            // Target chip picker (Local VIP vs Specific Subnet Route)
            let mut dst_chips = view()
                .flex_row()
                .flex_wrap()
                .gap(px(6.0))
                .child(action_button_xs(
                    "设备虚拟 IP",
                    if active_route.is_none() {
                        ButtonVariant::Primary
                    } else {
                        ButtonVariant::Secondary
                    },
                    p,
                    move || {
                        error_msg.set(None);
                        target_route.set(None);
                    },
                ));
            for route in &status.routes {
                let active = active_route.as_deref() == Some(route.route_id.as_str());
                let rid = route.route_id.clone();
                let lbl = format!("{} ({})", site_display_name(route), route.prefix);
                dst_chips = dst_chips.child(action_button_xs(
                    lbl,
                    if active {
                        ButtonVariant::Primary
                    } else {
                        ButtonVariant::Secondary
                    },
                    p,
                    move || {
                        error_msg.set(None);
                        target_route.set(Some(rid.clone()));
                    },
                ));
            }
            card = card.child(
                apple_list_row(p, true)
                    .flex_col()
                    .items_stretch()
                    .gap(px(6.0))
                    .child(
                        text("目标范围")
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_1),
                    )
                    .child(dst_chips)
                    .child(active_route.is_some().then(|| {
                        styled_input(p)
                            .label("目标子网 CIDR（可选）")
                            .placeholder("可选：限定子网 CIDR，留空表示整个站点网段")
                            .value(move || sub_prefix.get())
                            .on_change(move |v: &str| {
                                if error_msg.with_untracked(Option::is_some) {
                                    error_msg.set(None);
                                }
                                sub_prefix.set(v.to_owned());
                            })
                    })),
            );

            // Protocol chip picker
            let mut proto_chips = view().flex_row().flex_wrap().gap(px(6.0));
            for (proto_opt, lbl) in [
                (None, "全部"),
                (Some(VirtualNetworkProto::Tcp), "TCP"),
                (Some(VirtualNetworkProto::Udp), "UDP"),
                (Some(VirtualNetworkProto::Icmp), "ICMP"),
            ] {
                let active = active_proto == proto_opt;
                proto_chips = proto_chips.child(action_button_xs(
                    lbl,
                    if active {
                        ButtonVariant::Primary
                    } else {
                        ButtonVariant::Secondary
                    },
                    p,
                    move || {
                        error_msg.set(None);
                        selected_tpl.set(None);
                        proto_sig.set(proto_opt);
                        if !matches!(
                            proto_opt,
                            Some(VirtualNetworkProto::Tcp | VirtualNetworkProto::Udp)
                        ) {
                            ports_sig.set(String::new());
                        }
                    },
                ));
            }
            card = card.child(
                apple_list_row(p, true)
                    .flex_col()
                    .items_stretch()
                    .gap(px(6.0))
                    .child(
                        text("协议")
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_1),
                    )
                    .child(proto_chips),
            );

            // Ports input (shown for TCP / UDP)
            if matches!(
                active_proto,
                Some(VirtualNetworkProto::Tcp | VirtualNetworkProto::Udp)
            ) {
                let mut port_presets = view().flex_row().flex_wrap().gap(px(5.0));
                for (lbl, spec) in [
                    ("全部端口", ""),
                    (":22", "22"),
                    (":80, :443", "80, 443"),
                    (":3000-9000", "3000-9000"),
                ] {
                    port_presets = port_presets.child(action_button_xs(
                        lbl,
                        ButtonVariant::Ghost,
                        p,
                        move || {
                            error_msg.set(None);
                            selected_tpl.set(None);
                            ports_sig.set(spec.to_owned());
                        },
                    ));
                }
                card = card.child(
                    apple_list_row(p, true)
                        .flex_col()
                        .items_stretch()
                        .gap(px(6.0))
                        .child(
                            text("端口或区间（留空为全部端口）")
                                .text_size(px(12.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_1),
                        )
                        .child(port_presets)
                        .child(
                            styled_input(p)
                                .label("端口或区间")
                                .placeholder("如 22、8000-8100 或 22, 3000-9000")
                                .value(move || ports_sig.get())
                                .on_change(move |v: &str| {
                                    if error_msg.with_untracked(Option::is_some) {
                                        error_msg.set(None);
                                    }
                                    if selected_tpl.with_untracked(Option::is_some) {
                                        selected_tpl.set(None);
                                    }
                                    ports_sig.set(v.to_owned());
                                }),
                        ),
                );
            }

            body = body.child(card).child(dynamic(move || {
                error_msg.get().map(|err| inline_note(err, Tone::Red, p))
            }));

            let all_candidate_ids: Vec<VerifyingKeyId> =
                source_candidates.iter().map(|(id, _)| *id).collect();
            let can_submit = active_provider.is_some()
                && !all_candidate_ids.is_empty()
                && !snapshot.virtual_network_stale;

            body = body.child(
                action_button(
                    "保存并生效",
                    ButtonVariant::Primary,
                    can_submit,
                    move || {
                        let Some(provider_id) = active_provider else {
                            error_msg.set(Some("未找到有效的目标设备。".to_owned()));
                            return;
                        };
                        let peers = match selected_peer.get_untracked() {
                            Some(peer) => vec![peer],
                            None => all_candidate_ids.clone(),
                        };
                        if peers.is_empty() {
                            error_msg.set(Some("当前没有其他网络成员可应用此规则。".to_owned()));
                            return;
                        }
                        let selectors = match parse_ports_spec(
                            proto_sig.get_untracked(),
                            &ports_sig.get_untracked(),
                        ) {
                            Ok(list) => list,
                            Err(msg) => {
                                error_msg.set(Some(msg.to_owned()));
                                return;
                            }
                        };
                        let route_opt = target_route.get_untracked();
                        let sub_opt = if route_opt.is_some() {
                            let s = sub_prefix.get_untracked().trim().to_owned();
                            if !s.is_empty() && !valid_ipv4_cidr(&s) {
                                error_msg.set(Some(
                                    "目标子网 CIDR 格式无效，请填写如 192.168.1.0/25 或留空。"
                                        .to_owned(),
                                ));
                                return;
                            }
                            (!s.is_empty()).then_some(s)
                        } else {
                            None
                        };

                        let effect = Some(effect_sig.get_untracked());
                        let rule_count = selectors.len();
                        for selector in selectors {
                            if let Some(route_id) = &route_opt {
                                ui.send(Action::SetSubnetRule {
                                    provider: Some(provider_id),
                                    route_id: route_id.clone(),
                                    peers: peers.clone(),
                                    sub_prefix: sub_opt.clone(),
                                    selector,
                                    effect,
                                });
                            } else {
                                ui.send(Action::SetVirtualIpRule {
                                    provider: Some(provider_id),
                                    peers: peers.clone(),
                                    selector,
                                    effect,
                                });
                            }
                        }
                        error_msg.set(None);
                        ui.show_toast(format!("已提交 {rule_count} 条访问规则"));
                        ui.close_overlay();
                    },
                    p,
                )
                .w_full(),
            );

            body.into_element()
        }))
        .into_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calc_4via6_formats_full_and_compressed_prefixes() {
        let res = calc_4via6(
            "fd12:3456:789a:4601:0:7::/96",
            Some("192.168.1.0/24"),
            "192.168.1.100",
        )
        .unwrap();
        assert_eq!(res.ipv6, "fd12:3456:789a:4601:0:7:c0a8:0164");
        assert!(res.ipv6.parse::<Ipv6Addr>().is_ok());
        assert_eq!(res.http_url, "http://[fd12:3456:789a:4601:0:7:c0a8:0164]");
        assert_eq!(res.ping_cmd, "ping -6 fd12:3456:789a:4601:0:7:c0a8:0164");
        assert!(res.warn.is_none());

        let compressed = calc_4via6(
            "fd7a:1b2c:3d4e:4601::/96",
            Some("192.168.1.0/24"),
            "10.0.0.5",
        )
        .unwrap();
        assert_eq!(compressed.ipv6, "fd7a:1b2c:3d4e:4601::0a00:0005");
        assert!(compressed.ipv6.parse::<Ipv6Addr>().is_ok());
        assert!(compressed.warn.is_some());
    }

    #[test]
    fn calc_4via6_rejects_invalid_and_reserved_addresses() {
        assert!(calc_4via6("fd7a:1b2c:3d4e:4601::/96", None, "not-an-ip").is_err());
        assert!(calc_4via6("fd7a:1b2c:3d4e:4601::/96", None, "127.0.0.1").is_err());
        assert!(calc_4via6("fd7a:1b2c:3d4e:4601::/96", None, "192.168.1.0").is_err());
        assert!(calc_4via6("fd7a:1b2c:3d4e:4601::/96", None, "192.168.1.255").is_err());
        assert!(calc_4via6("fd7a:1b2c:3d4e:4601::/96", None, "224.0.0.1").is_err());
    }

    #[test]
    fn parse_ports_spec_splits_multi_port_lists() {
        let list = parse_ports_spec(Some(VirtualNetworkProto::Tcp), "22, 3000-9000").unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].port_start, Some(22));
        assert_eq!(list[0].port_end, Some(22));
        assert_eq!(list[1].port_start, Some(3000));
        assert_eq!(list[1].port_end, Some(9000));

        assert!(parse_ports_spec(Some(VirtualNetworkProto::Icmp), "22").is_err());
        assert!(parse_ports_spec(Some(VirtualNetworkProto::Tcp), "9000-3000").is_err());
        assert!(parse_ports_spec(Some(VirtualNetworkProto::Tcp), "0").is_err());
    }

    #[test]
    fn cidr_and_ula_validators_work() {
        assert!(valid_ipv4_cidr("192.168.1.0/24"));
        assert!(!valid_ipv4_cidr("192.168.1.0/33"));
        assert!(!valid_ipv4_cidr("not-cidr"));
        assert!(valid_ipv6_ula_48("fd7a:1b2c:3d4e::/48"));
        assert!(!valid_ipv6_ula_48("2001:db8::/48"));
        assert!(!valid_ipv6_ula_48("fd7a:1b2c:3d4e::/64"));
    }
}

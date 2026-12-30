//! Desktop Dev Workbench v18 (Windows 11 Fluent 2 + macOS Sequoia / AppleDesktop).
//!
//! Strictly implements the locked 5-layer desktop architecture with zero global selection linkage:
//! - Header: `远程开发` + online/paused pill + clickable relay pill + unified launcher picker
//! - L1: Pure inbound 3-tile strip (`远程终端`, `本机开放端口`, `访客链接`)
//! - L2: Compact static hardware nameplate cards (no eyebrow, 3 cols -> 2 cols on SplitView, max 2 rows)
//! - L3: Standalone `会话` wall (4 cols -> 2 cols on SplitView, max 2 rows, jewel emblems, 2-step kill)
//! - L4: Strict 2-column side-by-side split (`端口映射` + `快速内网服务` with 34px jump-node omnibar)
//! - L5: Collapsed offline / unavailable devices bar
//! - Win11 344px inline SplitView drawer (`render_win11_drawer`) & AppleDesktop sheet parity

use std::{
    cell::RefCell,
    collections::BTreeSet,
    rc::Rc,
};

use miocube_types::{
    NodeId,
    host_ipc::{
        AclService, ForwardProtocol, ForwardRuleSummary, ServeRuleProtocol,
        TerminalEnvironmentsDto, TerminalProviderConfigDto,
    },
};
use nsh_base::{button, input};
use nsh_core::{
    Color,
    element::{AnyElement, dynamic, set_clipboard_text, when},
    prelude::*,
};

use crate::{
    DevDrawer, Overlay, Ui,
    node::{Action, Device, OneShotSecretKind, Snapshot, TerminalPeerWorkspaces},
    shell_win11_v4::fluent_toggle_switch,
    terminal_launch::{self, LaunchOutcome, TERMINAL_APP_OPTIONS},
    theme_v4::{self, PlatformSkin, tabular_text},
    ui_icons::{FLUENT_ICON_STROKE, UiIcon, icon_view, icon_view_with_stroke},
    ui_kit::{
        ButtonVariant, RADIUS_SM, Tone, UiPalette, action_button, action_button_sm,
        action_button_xs, apple_group_card, apple_list_row, apple_seg_bar, apple_seg_item,
        apple_sheet, badge, control_height, copy_local_only_secret, fluent_content_dialog,
        inline_note, ios_switch, m3_bottom_sheet, raised_pill_for,
    },
    ui_preferences::{DevSecondaryLauncher, DevWebBookmark},
};

const MAX_WORKSPACES_PER_PEER: usize = 16;
const MAX_ACTIVE_FORWARDS: usize = 8;
const MAX_SERVE_PER_PROTO: usize = 32;
const MAX_WORKSPACE_NAME_LEN: usize = 64;

const DEV_ACL_SERVICES: [(AclService, &str); 4] = [
    (AclService::Terminal, "远程终端与会话"),
    (AclService::TcpForward, "TCP 端口转发"),
    (AclService::UdpForward, "UDP 端口转发"),
    (AclService::Web, "访问本机内网网页"),
];

const TERM_SHORT_LABELS: [(&str, &str); 5] = [
    ("system", "系统终端"),
    ("wt", "Win Terminal"),
    ("ghostty", "Ghostty"),
    ("wezterm", "WezTerm"),
    ("copy_only", "仅复制"),
];

#[derive(Clone, Debug, PartialEq, Eq)]
struct PausedForwardRule {
    id: String,
    peer: NodeId,
    bind_addr: String,
    target: String,
    protocol: ForwardProtocol,
}

thread_local! {
    static PAUSED_FORWARDS: RefCell<Vec<PausedForwardRule>> = const { RefCell::new(Vec::new()) };
}

fn paused_forwards_snapshot(active: &[ForwardRuleSummary]) -> Vec<PausedForwardRule> {
    PAUSED_FORWARDS.with(|cell| {
        let mut list = cell.borrow_mut();
        list.retain(|paused| {
            !active.iter().any(|live| {
                live.peer == paused.peer
                    && live.bind_addr == paused.bind_addr
                    && live.protocol.eq_ignore_ascii_case(paused.protocol.as_str())
            })
        });
        list.clone()
    })
}

fn record_paused_forward(rule: PausedForwardRule) {
    PAUSED_FORWARDS.with(|cell| {
        let mut list = cell.borrow_mut();
        list.retain(|item| {
            !(item.id == rule.id
                || (item.peer == rule.peer
                    && item.bind_addr == rule.bind_addr
                    && item.protocol == rule.protocol))
        });
        list.push(rule);
    });
}

fn remove_paused_forward(id: &str) -> Option<PausedForwardRule> {
    PAUSED_FORWARDS.with(|cell| {
        let mut list = cell.borrow_mut();
        let idx = list.iter().position(|item| item.id == id)?;
        Some(list.remove(idx))
    })
}

fn terminal_short_label(app: &str) -> &'static str {
    TERM_SHORT_LABELS
        .iter()
        .find(|(k, _)| *k == app)
        .map(|(_, short)| *short)
        .unwrap_or("系统终端")
}

fn now_ms() -> u64 {
    #[cfg(all(target_arch = "wasm32", feature = "web-host"))]
    {
        js_sys::Date::now() as u64
    }
    #[cfg(not(all(target_arch = "wasm32", feature = "web-host")))]
    {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64)
    }
}

fn remaining_label(until: u64, now: u64) -> String {
    let mins = until.saturating_sub(now).div_ceil(60_000);
    match mins {
        0 => "已到期".to_owned(),
        1..=59 => format!("剩余 {mins} 分钟"),
        _ => format!("剩余 {} 小时 {} 分钟", mins / 60, mins % 60),
    }
}

fn validate_workspace_name(value: &str) -> Result<(), &'static str> {
    let bytes = value.as_bytes();
    if bytes.is_empty()
        || bytes.len() > MAX_WORKSPACE_NAME_LEN
        || !bytes[0].is_ascii_alphanumeric()
        || !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err("会话名须以字母或数字开头，仅含字母、数字、_ 或 -，且不超过 64 字符");
    }
    Ok(())
}

fn parse_port_strict(raw: &str) -> Option<u16> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let port = trimmed.parse::<u16>().ok()?;
    (port > 0).then_some(port)
}

fn parse_remote_loopback_target(raw: &str) -> Option<(String, u16)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(port) = parse_port_strict(trimmed.strip_prefix(':').unwrap_or(trimmed)) {
        return Some((format!("127.0.0.1:{port}"), port));
    }
    if let Ok(addr) = trimmed.parse::<std::net::SocketAddr>()
        && addr.ip().is_loopback()
        && addr.port() > 0
    {
        return Some((addr.to_string(), addr.port()));
    }
    None
}

fn normalize_web_url(raw: &str) -> Option<String> {
    terminal_launch::normalize_http_service_url(raw).ok()
}

fn short_web_display(url: &str) -> String {
    let Some((scheme, rest)) = url
        .strip_prefix("https://")
        .map(|r| ("https", r))
        .or_else(|| url.strip_prefix("http://").map(|r| ("http", r)))
    else {
        return url.to_owned();
    };
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    let clean_path = if path == "/" { "" } else { path };
    let host_port = if let Some(port) = authority
        .strip_prefix("127.0.0.1:")
        .or_else(|| authority.strip_prefix("localhost:"))
        .or_else(|| authority.strip_prefix("[::1]:"))
    {
        format!(":{port}")
    } else if matches!(authority, "127.0.0.1" | "localhost" | "[::1]") {
        if scheme == "https" {
            ":443".to_owned()
        } else {
            ":80".to_owned()
        }
    } else {
        authority.to_owned()
    };
    format!("{host_port}{clean_path}")
}

fn badge_monogram(title: &str, url: &str) -> String {
    let trimmed = title.trim();
    if let Some(ch) = trimmed.chars().next() {
        return if ch.is_ascii_alphabetic() {
            ch.to_ascii_uppercase().to_string()
        } else {
            ch.to_string()
        };
    }
    let host = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);
    host.chars()
        .find(|c| c.is_alphanumeric())
        .map(|c| c.to_ascii_uppercase().to_string())
        .unwrap_or_else(|| "W".to_owned())
}

fn short_target_port(addr: &str) -> String {
    addr.rsplit_once(':')
        .map(|(_, port)| port.to_owned())
        .unwrap_or_else(|| addr.to_owned())
}

fn extract_port(addr: &str) -> Option<u16> {
    addr.parse::<std::net::SocketAddr>()
        .ok()
        .map(|s| s.port())
        .or_else(|| addr.rsplit_once(':').and_then(|(_, p)| parse_port_strict(p)))
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct PeerDevCaps {
    term: bool,
    tcp: bool,
    udp: bool,
    web: bool,
}

impl PeerDevCaps {
    fn any(self) -> bool {
        self.term || self.tcp || self.udp || self.web
    }
}

#[derive(Clone, PartialEq)]
struct DevHostItem {
    device: Device,
    route_label: String,
    is_relay: bool,
    caps: PeerDevCaps,
    workspaces: TerminalPeerWorkspaces,
}

#[derive(Clone, PartialEq)]
struct UnavailableHostItem {
    device: Device,
    reason: &'static str,
}

#[derive(Clone, PartialEq)]
struct SessionCardItem {
    peer_id: String,
    peer_name: String,
    is_relay: bool,
    workspace: String,
}

#[derive(Clone, PartialEq)]
struct UnifiedForwardItem {
    id: String,
    peer: NodeId,
    bind_addr: String,
    target: String,
    protocol: ForwardProtocol,
    active: bool,
    last_error: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ServeMasterState {
    tcp_enabled: bool,
    udp_enabled: bool,
    has_udp_rules: bool,
}

impl ServeMasterState {
    fn effective_enabled(self) -> bool {
        self.tcp_enabled || (self.has_udp_rules && self.udp_enabled)
    }

    fn protocol_enabled(self, protocol: ForwardProtocol) -> bool {
        match protocol {
            ForwardProtocol::Tcp => self.tcp_enabled,
            ForwardProtocol::Udp => self.udp_enabled,
        }
    }
}

fn peer_display_name(device: &Device) -> String {
    device
        .display_name
        .clone()
        .unwrap_or_else(|| crate::short_id(&device.id).to_owned())
}

fn ssh_target_for_peer(snapshot: &Snapshot, peer_id: &str) -> String {
    snapshot
        .devices
        .iter()
        .find(|d| d.id == peer_id)
        .map(peer_display_name)
        .unwrap_or_else(|| peer_id.to_owned())
}

fn peer_mesh_ipv4(snapshot: &Snapshot, peer_id: &str) -> Option<String> {
    let vn = snapshot.virtual_network.as_ref()?;
    if !vn.enabled {
        return None;
    }
    vn.peers
        .iter()
        .find(|peer| peer.peer.to_string() == peer_id)
        .and_then(|peer| peer.ipv4.clone())
}

fn remote_service_usable(snapshot: &Snapshot, device: &Device, service: AclService) -> bool {
    let Ok(node_id) = device.id.parse::<NodeId>() else {
        return true;
    };
    let Some(remote) = snapshot
        .host_features
        .as_ref()
        .and_then(|f| f.remote_acl.as_ref())
    else {
        return true;
    };
    let Some(svc) = remote
        .services
        .iter()
        .find(|s| s.provider == node_id && s.service == service)
    else {
        return true;
    };
    svc.supported.unwrap_or(true) && svc.enabled.unwrap_or(true) && svc.allowed
}

fn peer_dev_caps(snapshot: &Snapshot, device: &Device) -> PeerDevCaps {
    PeerDevCaps {
        term: remote_service_usable(snapshot, device, AclService::Terminal),
        tcp: remote_service_usable(snapshot, device, AclService::TcpForward),
        udp: remote_service_usable(snapshot, device, AclService::UdpForward),
        web: remote_service_usable(snapshot, device, AclService::Web),
    }
}

fn serve_master_state(snapshot: &Snapshot) -> ServeMasterState {
    let local_services = snapshot
        .host_features
        .as_ref()
        .and_then(|f| f.local_acl.as_ref())
        .map(|acl| acl.services.as_slice())
        .unwrap_or(&[]);
    let serve_rules = snapshot
        .host_features
        .as_ref()
        .and_then(|f| f.serve_rules.as_deref())
        .unwrap_or(&[]);
    let tcp_enabled = local_services
        .iter()
        .find(|s| s.service == AclService::TcpForward)
        .map(|s| s.enabled)
        .unwrap_or_else(|| {
            serve_rules
                .iter()
                .any(|r| r.protocol != ServeRuleProtocol::Udp && r.master_enabled)
        });
    let udp_enabled = local_services
        .iter()
        .find(|s| s.service == AclService::UdpForward)
        .map(|s| s.enabled)
        .unwrap_or_else(|| {
            serve_rules
                .iter()
                .any(|r| r.protocol == ServeRuleProtocol::Udp && r.master_enabled)
        });
    let has_udp_rules = serve_rules
        .iter()
        .any(|r| r.protocol == ServeRuleProtocol::Udp);
    ServeMasterState {
        tcp_enabled,
        udp_enabled,
        has_udp_rules,
    }
}

fn local_service_acl_gaps(
    snapshot: &Snapshot,
    service: AclService,
    peers: &[NodeId],
) -> (bool, bool, Vec<NodeId>) {
    let local_acl = snapshot
        .host_features
        .as_ref()
        .and_then(|f| f.local_acl.as_ref());
    let has_local_acl = local_acl.is_some();
    let row = local_acl.and_then(|acl| acl.services.iter().find(|s| s.service == service));
    let master_enabled = row.map(|r| r.enabled).unwrap_or_else(|| {
        let master = serve_master_state(snapshot);
        match service {
            AclService::UdpForward => master.protocol_enabled(ForwardProtocol::Udp),
            _ => master.protocol_enabled(ForwardProtocol::Tcp),
        }
    });
    let missing_peers = peers
        .iter()
        .copied()
        .filter(|peer| {
            row.is_none_or(|r| {
                !crate::settings_sheet_v4::acl_peer_allowed(
                    r.members_default_allow,
                    &r.peer_rules,
                    peer,
                )
            })
        })
        .collect();
    (has_local_acl, master_enabled, missing_peers)
}

fn local_terminal_provider(snapshot: &Snapshot) -> Option<TerminalProviderConfigDto> {
    snapshot.terminal_provider.clone().or_else(|| {
        snapshot
            .host_features
            .as_ref()
            .and_then(|f| f.terminal_provider.clone())
    })
}

fn local_terminal_enabled(snapshot: &Snapshot) -> bool {
    if let Some(cfg) = local_terminal_provider(snapshot) {
        return cfg.enabled;
    }
    snapshot
        .host_features
        .as_ref()
        .and_then(|f| f.local_acl.as_ref())
        .and_then(|acl| acl.services.iter().find(|s| s.service == AclService::Terminal))
        .map(|s| s.enabled)
        .unwrap_or(false)
}

fn local_web_enabled(snapshot: &Snapshot) -> bool {
    snapshot
        .host_features
        .as_ref()
        .and_then(|f| f.local_acl.as_ref())
        .and_then(|acl| acl.services.iter().find(|s| s.service == AclService::Web))
        .map(|s| s.enabled)
        .unwrap_or_else(|| !local_web_origins(snapshot).is_empty())
}

fn local_web_origins(snapshot: &Snapshot) -> Vec<String> {
    if !snapshot.web_origins.is_empty() {
        return snapshot.web_origins.clone();
    }
    snapshot
        .host_features
        .as_ref()
        .map(|f| f.web_origins.clone())
        .unwrap_or_default()
}

fn local_web_trust_roots_pem(snapshot: &Snapshot) -> Vec<String> {
    if !snapshot.web_trust_roots_pem.is_empty() {
        snapshot.web_trust_roots_pem.clone()
    } else {
        snapshot
            .host_features
            .as_ref()
            .map(|f| f.web_trust_roots_pem.clone())
            .unwrap_or_default()
    }
}

fn local_is_admin(snapshot: &Snapshot) -> bool {
    snapshot.administrator || snapshot.devices.iter().any(|d| d.own && d.administrator)
}

fn local_guest_service_enabled(snapshot: &Snapshot, service: AclService) -> bool {
    match service {
        AclService::Terminal => local_terminal_enabled(snapshot),
        AclService::TcpForward => serve_master_state(snapshot).tcp_enabled,
        AclService::UdpForward => serve_master_state(snapshot).udp_enabled,
        AclService::Web => local_web_enabled(snapshot),
        _ => snapshot
            .host_features
            .as_ref()
            .and_then(|f| f.local_acl.as_ref())
            .and_then(|acl| acl.services.iter().find(|s| s.service == service))
            .map(|s| s.enabled)
            .unwrap_or(false),
    }
}

fn local_peer_acl_allowed(snapshot: &Snapshot, service: AclService, peer: &NodeId) -> bool {
    snapshot
        .host_features
        .as_ref()
        .and_then(|f| f.local_acl.as_ref())
        .and_then(|acl| acl.services.iter().find(|s| s.service == service))
        .map(|row| {
            crate::settings_sheet_v4::acl_peer_allowed(
                row.members_default_allow,
                &row.peer_rules,
                peer,
            )
        })
        .unwrap_or(true)
}

fn local_service_denied_count(snapshot: &Snapshot, service: AclService) -> usize {
    snapshot
        .devices
        .iter()
        .filter(|d| !d.own)
        .filter_map(|d| d.id.parse::<NodeId>().ok())
        .filter(|nid| !local_peer_acl_allowed(snapshot, service, nid))
        .count()
}

fn compact_route_label(route_label: &str) -> (String, bool) {
    let trimmed = route_label.trim();
    if trimmed.is_empty() || trimmed == "链路状态未报告" || trimmed == "未选中路径" {
        return ("已就绪".to_owned(), false);
    }
    if let Some(rest) = trimmed.strip_prefix("中转偏慢 · ") {
        return (format!("中继 {rest}"), true);
    }
    if let Some(rest) = trimmed.strip_prefix("中转 ") {
        return (format!("中继 {rest}"), true);
    }
    if trimmed == "中转连接" {
        return ("中继".to_owned(), true);
    }
    let is_relay = trimmed.contains("中继") || trimmed.contains("中转");
    (trimmed.to_owned(), is_relay)
}

fn suggest_local_port(forwards: &[ForwardRuleSummary], preferred: u16) -> u16 {
    let used: BTreeSet<u16> = forwards
        .iter()
        .filter_map(|r| extract_port(&r.bind_addr))
        .collect();
    let mut candidate = preferred.max(1024);
    for _ in 0..u16::MAX {
        if !used.contains(&candidate) {
            return candidate;
        }
        candidate = if candidate == u16::MAX {
            1024
        } else {
            candidate + 1
        };
    }
    preferred
}

fn find_active_ssh_forward_port(forwards: &[ForwardRuleSummary], peer_id: &str) -> Option<u16> {
    let Ok(nid) = peer_id.parse::<NodeId>() else {
        return None;
    };
    forwards
        .iter()
        .find(|f| {
            f.peer == nid
                && f.protocol.eq_ignore_ascii_case("tcp")
                && extract_port(&f.target) == Some(22)
        })
        .and_then(|f| extract_port(&f.bind_addr))
}

fn launch_terminal_action(ui: Ui, peer: &str, workspace: Option<&str>) {
    let preferred = ui.preferred_terminal.get_untracked();
    match terminal_launch::launch_or_copy(peer, workspace, &preferred) {
        LaunchOutcome::Launched(cmd) => ui.show_toast(format!("已打开终端：{cmd}")),
        LaunchOutcome::Copied(cmd) => ui.show_toast(format!("已复制终端命令：{cmd}")),
        LaunchOutcome::Failed(msg) => ui.show_toast(msg),
    }
}

fn launch_secondary_action(ui: Ui, peer_id: &str, peer_name: &str) {
    let launcher = ui.dev_secondary_launcher.get_untracked();
    if launcher.is_hidden() {
        return;
    }
    let (existing_port, active_count, forwards, mesh_ip) = ui.state.with_untracked(|s| {
        let fwds = s
            .host_features
            .as_ref()
            .and_then(|f| f.forward_rules.clone())
            .unwrap_or_default();
        let existing = find_active_ssh_forward_port(&fwds, peer_id);
        let mesh = peer_mesh_ipv4(s, peer_id);
        (existing, fwds.len(), fwds, mesh)
    });

    if let Some(port) = existing_port {
        match terminal_launch::launch_secondary_tool(&launcher, peer_name, Some(port)) {
            LaunchOutcome::Launched(cmd) => {
                ui.show_toast(format!("已复用 :{} 隧道并启动 {}：{cmd}", port, launcher.label()))
            }
            LaunchOutcome::Copied(cmd) => {
                ui.show_toast(format!("已复制 {} 启动命令：{cmd}", launcher.label()))
            }
            LaunchOutcome::Failed(msg) => ui.show_toast(msg),
        }
        return;
    }

    if let Ok(nid) = peer_id.parse::<NodeId>() {
        if active_count < MAX_ACTIVE_FORWARDS {
            let lport = suggest_local_port(&forwards, 2222);
            ui.send(Action::StartForward {
                peer: nid,
                bind_addr: format!("127.0.0.1:{lport}"),
                target: "127.0.0.1:22".to_owned(),
                protocol: ForwardProtocol::Tcp,
            });
            match terminal_launch::launch_secondary_tool(&launcher, peer_name, Some(lport)) {
                LaunchOutcome::Launched(cmd) => ui.show_toast(format!(
                    "已建立 127.0.0.1:{lport} → {peer_name}:22 并启动 {}：{cmd}",
                    launcher.label()
                )),
                LaunchOutcome::Copied(cmd) => ui.show_toast(format!(
                    "已建立 127.0.0.1:{lport} → {peer_name}:22，已复制命令：{cmd}"
                )),
                LaunchOutcome::Failed(msg) => ui.show_toast(msg),
            }
            return;
        }
    }

    let target_host = mesh_ip.as_deref().unwrap_or(peer_name);
    match terminal_launch::launch_secondary_tool(&launcher, target_host, None) {
        LaunchOutcome::Launched(cmd) => ui.show_toast(format!("已启动 {}：{cmd}", launcher.label())),
        LaunchOutcome::Copied(cmd) => {
            ui.show_toast(format!("已复制 {} 启动命令：{cmd}", launcher.label()))
        }
        LaunchOutcome::Failed(msg) => ui.show_toast(msg),
    }
}

fn copy_ssh_tunnel_command(ui: Ui, peer_id: &str, peer_name: &str) {
    let (existing_port, active_count, forwards) = ui.state.with_untracked(|s| {
        let fwds = s
            .host_features
            .as_ref()
            .and_then(|f| f.forward_rules.clone())
            .unwrap_or_default();
        let existing = find_active_ssh_forward_port(&fwds, peer_id);
        (existing, fwds.len(), fwds)
    });

    if let Some(port) = existing_port {
        let cmd = format!("ssh -p {port} 127.0.0.1");
        let _ = set_clipboard_text(cmd.clone());
        ui.show_toast(format!("已复制（复用 {peer_name}:22）：{cmd}"));
        return;
    }

    if let Ok(nid) = peer_id.parse::<NodeId>() {
        if active_count >= MAX_ACTIVE_FORWARDS {
            ui.show_toast("已达 8/8 活跃映射上限，请先关闭其他通道".into());
            return;
        }
        let lport = suggest_local_port(&forwards, 2222);
        ui.send(Action::StartForward {
            peer: nid,
            bind_addr: format!("127.0.0.1:{lport}"),
            target: "127.0.0.1:22".to_owned(),
            protocol: ForwardProtocol::Tcp,
        });
        let cmd = format!("ssh -p {lport} 127.0.0.1");
        let _ = set_clipboard_text(cmd.clone());
        ui.show_toast(format!("已建立 :{} → {peer_name}:22 并复制：{cmd}", lport));
    } else {
        let cmd = terminal_launch::ssh_command_string(peer_name, None);
        let _ = set_clipboard_text(cmd.clone());
        ui.show_toast(format!("已复制：{cmd}"));
    }
}

// ============================================================================
// Skin-Adaptive Primitives (Fluent 2 Win11 vs Sequoia AppleDesktop)
// ============================================================================

fn is_win11(skin: PlatformSkin) -> bool {
    skin == PlatformSkin::FluentWin11
}

fn dev_icon(icon: UiIcon, size_px: f32, color: Color, skin: PlatformSkin) -> AnyElement {
    if is_win11(skin) {
        icon_view_with_stroke(icon, size_px, color, FLUENT_ICON_STROKE).into_element()
    } else {
        icon_view(icon, size_px, color).into_element()
    }
}

fn dev_switch(
    label: &'static str,
    checked: impl Fn() -> bool + 'static,
    disabled: bool,
    skin: PlatformSkin,
    p: UiPalette,
    on_toggle: impl Fn(bool) + 'static,
) -> AnyElement {
    if is_win11(skin) {
        fluent_toggle_switch(
            Some(SharedString::from(label)),
            checked,
            disabled,
            false,
            on_toggle,
            p,
        )
    } else {
        ios_switch(
            Some(SharedString::from(label)),
            checked,
            disabled,
            true,
            on_toggle,
            p,
        )
    }
}

fn dev_card_surface(skin: PlatformSkin, p: UiPalette) -> View {
    let dark = p.is_dark();
    if is_win11(skin) {
        view()
            .rounded(px(8.0))
            .bg(p.bg_card)
            .border_1()
            .border_color(p.border)
    } else {
        view()
            .rounded(px(14.0))
            .bg(p.bg_card)
            .border_1()
            .border_color(p.border)
            .shadow([raised_pill_for(2.0, dark)])
    }
}

fn dev_hd_action_btn(
    label: impl Into<String>,
    disabled: bool,
    skin: PlatformSkin,
    p: UiPalette,
    on_press: impl Fn() + 'static,
) -> AnyElement {
    let label = SharedString::from(label.into());
    let win = is_win11(skin);
    button()
        .accessibility_label(Some(label.clone()))
        .disabled(disabled)
        .flex_row()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .h(px(if win { 26.0 } else { 24.0 }))
        .px(px(9.0))
        .rounded(px(if win { 4.0 } else { 6.0 }))
        .bg(if win { p.bg_card } else { p.bg_well })
        .when(win, |b| {
            b.border_1()
                .border_color(p.border_strong)
                .border_b_color(p.ctrl_border_bottom)
        })
        .hover(move |s| s.bg(p.bg_hover))
        .disabled_style(|s| s.opacity(0.4))
        .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
        .on_press(on_press)
        .child(
            text(label)
                .text_size(px(if win { 12.0 } else { 11.5 }))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.text_1),
        )
        .into_element()
}

fn dev_compact_icon_btn(
    icon: UiIcon,
    icon_size: f32,
    btn_size: f32,
    a11y: impl Into<String>,
    active: bool,
    skin: PlatformSkin,
    p: UiPalette,
    on_press: impl Fn() + 'static,
) -> AnyElement {
    let a11y = SharedString::from(a11y.into());
    let win = is_win11(skin);
    button()
        .accessibility_label(Some(a11y))
        .flex_shrink_0()
        .size(px(btn_size))
        .rounded(px(if win { 4.0 } else { 6.0 }))
        .items_center()
        .justify_center()
        .bg(if active {
            p.bg_hover
        } else {
            Color::TRANSPARENT
        })
        .hover(move |s| s.bg(p.bg_hover))
        .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
        .on_press(on_press)
        .child(dev_icon(
            icon,
            icon_size,
            if active { p.text_1 } else { p.text_2 },
            skin,
        ))
        .into_element()
}

fn dev_drawer_input(
    label: &'static str,
    placeholder: &'static str,
    value: Signal<String>,
    auto_focus: bool,
    on_submit: Option<Rc<dyn Fn()>>,
    skin: PlatformSkin,
    p: UiPalette,
) -> nsh_base::Input {
    let win = is_win11(skin);
    let mut field = input()
        .label(label)
        .placeholder(placeholder)
        .value(move || value.get())
        .on_change(move |v: &str| value.set(v.to_owned()))
        .h(px(control_height(32.0)))
        .px(px(10.0))
        .border_1()
        .border_color(p.border_strong)
        .rounded(px(if win { 4.0 } else { RADIUS_SM }))
        .bg(p.bg_card)
        .text_color(p.text_1)
        .focus(move |style| style.border_color(p.accent));
    if auto_focus {
        field = field.auto_focus(true);
    }
    if let Some(submit) = on_submit {
        field = field.on_submit(move |_: &str| submit());
    }
    field
}

fn dev_chip_btn(
    label: impl Into<String>,
    selected: bool,
    disabled: bool,
    p: UiPalette,
    on_press: impl Fn() + 'static,
) -> AnyElement {
    let label = SharedString::from(label.into());
    button()
        .accessibility_label(Some(label.clone()))
        .disabled(disabled)
        .flex_row()
        .items_center()
        .gap(px(5.0))
        .h(px(control_height(28.0)))
        .px(px(10.0))
        .rounded_full()
        .border_1()
        .border_color(if selected { p.accent } else { p.border })
        .bg(if selected { p.accent } else { p.bg_subtle })
        .hover(move |s| s.bg(if selected { p.accent_hover } else { p.bg_hover }))
        .disabled_style(|s| s.opacity(0.4))
        .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
        .on_press(on_press)
        .child(
            text(label)
                .text_size(px(12.0))
                .font_weight(if selected {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::MEDIUM
                })
                .text_color(if selected { p.on_accent } else { p.text_1 }),
        )
        .into_element()
}

fn skin_modal_shell(
    skin: PlatformSkin,
    title: impl Into<String>,
    desktop_width: f32,
    body: AnyElement,
    footer: AnyElement,
    on_close: impl Fn() + 'static,
    p: UiPalette,
) -> AnyElement {
    let title = title.into();
    match skin {
        PlatformSkin::FluentWin11 => fluent_content_dialog(&p, title, body, footer, on_close),
        PlatformSkin::Material3Android => m3_bottom_sheet(
            &p,
            Some(title),
            view()
                .flex_col()
                .gap(px(12.0))
                .child(body)
                .child(footer)
                .into_element(),
            on_close,
        ),
        PlatformSkin::AppleDesktop => apple_sheet(title, desktop_width, None, on_close, p)
            .child(body)
            .child(footer)
            .into_element(),
    }
}

// ============================================================================
// Main Entry: Desktop Dev Workbench v18 (5 Locked Layers)
// ============================================================================

pub(crate) fn render(ui: Ui, p: UiPalette) -> AnyElement {
    let skin = ui.skin();
    let win = is_win11(skin);

    let partitioned = computed(move || {
        ui.state.with(|snapshot| {
            let mut online = Vec::new();
            let mut unavail = Vec::new();
            for device in snapshot.devices.iter().filter(|d| !d.own) {
                let caps = peer_dev_caps(snapshot, device);
                let (raw_route, connected, _) =
                    crate::devices_v3::device_connection(snapshot, device);
                let link_ready = connected || raw_route == "链路状态未报告";
                if link_ready && caps.any() {
                    let (route_label, is_relay) = compact_route_label(&raw_route);
                    let workspaces = snapshot
                        .terminal_workspaces
                        .get(&device.id)
                        .cloned()
                        .unwrap_or_default();
                    online.push(DevHostItem {
                        device: device.clone(),
                        route_label,
                        is_relay,
                        caps,
                        workspaces,
                    });
                } else {
                    let reason = if !link_ready {
                        "当前离线"
                    } else {
                        "未开放开发服务"
                    };
                    unavail.push(UnavailableHostItem {
                        device: device.clone(),
                        reason,
                    });
                }
            }
            (online, unavail)
        })
    });

    let online_peers = computed(move || partitioned.with(|(on, _)| on.clone()));
    let unavailable_peers = computed(move || partitioned.with(|(_, off)| off.clone()));

    let all_sessions = computed(move || {
        online_peers.with(|peers| {
            let mut out = Vec::new();
            for host in peers {
                if !host.caps.term {
                    continue;
                }
                let pname = peer_display_name(&host.device);
                for ws in &host.workspaces.workspaces {
                    out.push(SessionCardItem {
                        peer_id: host.device.id.clone(),
                        peer_name: pname.clone(),
                        is_relay: host.is_relay,
                        workspace: ws.clone(),
                    });
                }
            }
            out
        })
    });

    // Auto-fetch tmux workspaces once per online terminal-capable peer.
    let fetched_peers = signal(BTreeSet::<String>::new());
    let term_peer_ids = computed(move || {
        online_peers.with(|list| {
            list.iter()
                .filter(|h| h.caps.term)
                .map(|h| h.device.id.clone())
                .collect::<Vec<_>>()
        })
    });
    effect(move || {
        let peers = term_peer_ids.get();
        for peer in peers {
            let need = fetched_peers.with_untracked(|seen| !seen.contains(&peer));
            if need {
                fetched_peers.update(|seen| {
                    seen.insert(peer.clone());
                });
                ui.send(Action::ListTerminalWorkspaces { peer });
            }
        }
    });

    // Watch `Snapshot.last_web_proxy` and open the ephemeral loopback URL in the native browser.
    let last_opened_proxy = signal(ui.state.with_untracked(|s| {
        s.last_web_proxy.as_ref().map(|proxy| proxy.id.clone())
    }));
    effect(move || {
        let proxy = ui.state.with(|s| s.last_web_proxy.clone());
        if let Some(session) = proxy
            && last_opened_proxy.get_untracked().as_deref() != Some(session.id.as_str())
        {
            last_opened_proxy.set(Some(session.id.clone()));
            if terminal_launch::open_external_url(&session.local_url) {
                ui.show_toast(format!(
                    "已在系统浏览器打开：{}",
                    short_web_display(&session.origin)
                ));
            } else {
                let _ = set_clipboard_text(session.local_url.clone());
                ui.show_toast(format!(
                    "已建立本地隔离代理，请访问已复制的链接：{}",
                    session.local_url
                ));
            }
        }
    });

    // Watch `Snapshot.last_created_terminal` and open the created workspace only after remote creation succeeds.
    let last_seen_term_seq = signal(
        ui.state
            .with_untracked(|s| s.last_created_terminal.as_ref().map(|(seq, _, _)| *seq))
            .unwrap_or(0),
    );
    effect(move || {
        let created = ui.state.with(|s| s.last_created_terminal.clone());
        if let Some((seq, peer_id, workspace)) = created
            && seq != last_seen_term_seq.get_untracked()
        {
            last_seen_term_seq.set(seq);
            let target_name = ui.state.with_untracked(|s| ssh_target_for_peer(s, &peer_id));
            launch_terminal_action(ui, &target_name, Some(&workspace));
        }
    });

    let launcher_modal_open = signal(false);
    let confirm_kill_ws = signal(Option::<(String, String)>::None);
    let offline_open = signal(false);
    let show_all_bookmarks = signal(false);
    let paused_rev = signal(0u64);
    let omni_via_peer = signal(String::new());
    let omni_via_picker_open = signal(false);
    let omni_url_draft = signal(String::new());

    let narrow = computed(move || {
        let drawer_open = win && ui.dev_drawer.with(Option::is_some);
        drawer_open || ui.devices_home.width.get() < 860.0
    });

    let peer_cols = computed(move || {
        let w = ui.devices_home.width.get();
        if w < 520.0 {
            1u16
        } else if narrow.get() {
            2u16
        } else {
            3u16
        }
    });

    let session_cols = computed(move || {
        let w = ui.devices_home.width.get();
        if w < 520.0 {
            1u16
        } else if narrow.get() {
            2u16
        } else {
            4u16
        }
    });

    let unified_forwards = computed(move || {
        let _ = paused_rev.get();
        ui.state.with(|s| {
            let active = s
                .host_features
                .as_ref()
                .and_then(|f| f.forward_rules.as_deref())
                .unwrap_or(&[]);
            let paused = paused_forwards_snapshot(active);
            let mut out = Vec::with_capacity(active.len() + paused.len());
            for rule in active {
                let proto = if rule.protocol.eq_ignore_ascii_case("udp") {
                    ForwardProtocol::Udp
                } else {
                    ForwardProtocol::Tcp
                };
                out.push(UnifiedForwardItem {
                    id: rule.id.clone(),
                    peer: rule.peer,
                    bind_addr: rule.bind_addr.clone(),
                    target: rule.target.clone(),
                    protocol: proto,
                    active: true,
                    last_error: rule.last_error.clone(),
                });
            }
            for rule in paused {
                out.push(UnifiedForwardItem {
                    id: rule.id,
                    peer: rule.peer,
                    bind_addr: rule.bind_addr,
                    target: rule.target,
                    protocol: rule.protocol,
                    active: false,
                    last_error: None,
                });
            }
            out
        })
    });

    let h_pad = move || {
        let drawer_open = win && ui.dev_drawer.with(Option::is_some);
        if ui.devices_home.width.get() < 640.0 {
            px(14.0)
        } else if drawer_open {
            px(18.0)
        } else if win {
            px(26.0)
        } else {
            px(22.0)
        }
    };

    // ---- Top Header ----
    let header = render_header(ui, online_peers, launcher_modal_open, skin, p);

    // ---- L1: Pure Inbound 3-Tile Strip ----
    let l1_strip = render_l1_inbound_strip(ui, skin, p);

    // ---- L2: Compact Static Hardware Nameplate Cards (ZERO Eyebrow, ZERO Selection) ----
    let l2_peers = render_l2_peer_grid(ui, online_peers, unavailable_peers, peer_cols, skin, p);

    // ---- L3: Standalone 「会话」 Wall (Title strictly "会话", ZERO Linkage) ----
    let l3_sessions = render_l3_sessions(
        ui,
        online_peers,
        all_sessions,
        session_cols,
        confirm_kill_ws,
        skin,
        p,
    );

    // ---- L4: STRICT 2-Column Side-by-Side Split (Forwards Left + Quick Web Right) ----
    let l4_split = view()
        .flex_row()
        .items_stretch()
        .gap(px(if win { 12.0 } else { 14.0 }))
        .child(
            render_l4_forwards_panel(ui, online_peers, unified_forwards, paused_rev, skin, p)
                .w(px(0.0))
                .flex_1()
                .min_w(px(0.0)),
        )
        .child(
            render_l4_web_panel(
                ui,
                online_peers,
                omni_via_peer,
                omni_via_picker_open,
                omni_url_draft,
                show_all_bookmarks,
                skin,
                p,
            )
            .w(px(0.0))
            .flex_1()
            .min_w(px(0.0)),
        );

    // ---- L5: Collapsed Offline / Unavailable Bar ----
    let l5_offline = when(
        move || unavailable_peers.with(|v| !v.is_empty()),
        move || render_l5_unavailable_bar(ui, unavailable_peers, offline_open, skin, p),
    );

    view()
        .flex_col()
        .flex_1()
        .min_h(px(0.0))
        .bg(if win { Color::TRANSPARENT } else { p.bg_canvas })
        .child(
            scroll()
                .flex_1()
                .min_h(px(0.0))
                .bg(if win { Color::TRANSPARENT } else { p.bg_canvas })
                .child(
                    view()
                        .flex_col()
                        .gap(px(if win { 12.0 } else { 15.0 }))
                        .px(h_pad)
                        .pt(px(if win { 14.0 } else { 18.0 }))
                        .pb(px(24.0))
                        .child(header)
                        .child(l1_strip)
                        .child(l2_peers)
                        .child(l3_sessions)
                        .child(l4_split)
                        .child(l5_offline),
                ),
        )
        .child(when(launcher_modal_open, move || {
            render_launcher_picker_modal(ui, launcher_modal_open, skin, p)
        }))
        // AppleDesktop hosts DevDrawer in an opaque apple_sheet reusing the exact same body.
        .child(dynamic(move || {
            if win {
                return None;
            }
            let drawer = ui.dev_drawer.get()?;
            Some(render_apple_drawer_sheet(ui, drawer, p))
        }))
        .into_element()
}

fn render_header(
    ui: Ui,
    online_peers: Memo<Vec<DevHostItem>>,
    launcher_modal_open: Signal<bool>,
    skin: PlatformSkin,
    p: UiPalette,
) -> AnyElement {
    let win = is_win11(skin);
    let left = dynamic(move || {
        let paused = ui.state.with(|s| s.network_paused);
        let (online_cnt, relay_cnt, first_relay_name) = online_peers.with(|peers| {
            let mut rcnt = 0usize;
            let mut first = None;
            for host in peers {
                if host.is_relay {
                    rcnt += 1;
                    if first.is_none() {
                        first = Some(peer_display_name(&host.device));
                    }
                }
            }
            (peers.len(), rcnt, first)
        });

        let status_dot_color = if paused {
            p.amber
        } else if online_cnt > 0 {
            p.green
        } else {
            p.dot_offline
        };
        let status_label = if paused {
            "网络已暂停".to_owned()
        } else {
            format!("{online_cnt} 台在线")
        };

        let mut row = view()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(8.0))
            .child(
                text("远程开发")
                    .text_size(px(if win { 22.0 } else { 20.0 }))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.text_1),
            )
            .child(
                button()
                    .accessibility_label(Some(SharedString::from(status_label.clone())))
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .h(px(26.0))
                    .px(px(10.0))
                    .rounded_full()
                    .bg(p.bg_card)
                    .border_1()
                    .border_color(p.border)
                    .hover(move |s| s.bg(p.bg_hover))
                    .on_press(move || ui.overlay.set(Some(Overlay::StatusPopover)))
                    .child(
                        view()
                            .size(px(7.0))
                            .flex_shrink_0()
                            .rounded_full()
                            .bg(status_dot_color),
                    )
                    .child(
                        tabular_text(status_label)
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_2),
                    ),
            );

        if relay_cnt > 0 {
            let relay_text = match first_relay_name {
                Some(name) => format!("{relay_cnt} 台经中继 · {name}"),
                None => format!("{relay_cnt} 台经中继"),
            };
            row = row.child(
                button()
                    .accessibility_label(Some(SharedString::from(format!(
                        "查看中继诊断：{relay_text}"
                    ))))
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .h(px(26.0))
                    .px(px(10.0))
                    .rounded_full()
                    .bg(p.amber_soft)
                    .border_1()
                    .border_color(p.amber_border)
                    .hover(move |s| s.opacity(0.9))
                    .on_press(move || ui.open_diag(None))
                    .child(dev_icon(UiIcon::Warning, 12.0, p.amber_ink, skin))
                    .child(
                        tabular_text(relay_text)
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.amber_ink),
                    ),
            );
        }

        row.into_element()
    });

    let right = dynamic(move || {
        let term_short = terminal_short_label(&ui.preferred_terminal.get());
        let secondary = ui.dev_secondary_launcher.get();
        let summary = if secondary.is_hidden() {
            term_short.to_owned()
        } else {
            format!("{term_short} · {}", secondary.label())
        };
        let a11y = format!("启动器 {summary}");
        button()
            .accessibility_label(Some(SharedString::from(a11y)))
            .flex_row()
            .flex_shrink_0()
            .items_center()
            .gap(px(6.0))
            .h(px(if win { 28.0 } else { 26.0 }))
            .px(px(10.0))
            .rounded(px(if win { 4.0 } else { 7.0 }))
            .bg(p.bg_card)
            .border_1()
            .border_color(p.border_strong)
            .when(win, |b| b.border_b_color(p.ctrl_border_bottom))
            .hover(move |s| s.bg(p.bg_hover))
            .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
            .on_press(move || launcher_modal_open.set(true))
            .child(
                text("启动器")
                    .text_size(px(12.0))
                    .font_weight(FontWeight::NORMAL)
                    .text_color(p.text_2),
            )
            .child(
                text(summary)
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.text_1),
            )
            .child(dev_icon(UiIcon::ChevronDown, 11.0, p.text_3, skin))
            .into_element()
    });

    view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .child(left)
        .child(right)
        .into_element()
}

// ============================================================================
// L1: Pure Inbound 3-Tile Strip
// ============================================================================

fn render_l1_inbound_strip(ui: Ui, skin: PlatformSkin, p: UiPalette) -> AnyElement {
    let win = is_win11(skin);
    let tile_h = if win { 56.0 } else { 64.0 };
    let tile_r = if win { 8.0 } else { 14.0 };

    // Tile 1: 远程终端
    let tile_term = dynamic(move || {
        let (enabled, sub, warn, current_cfg) = ui.state.with(|s| {
            let on = local_terminal_enabled(s);
            let cfg = local_terminal_provider(s).unwrap_or_default();
            let env = s.terminal_environments.as_ref();
            let denied = local_service_denied_count(s, AclService::Terminal);
            if !on {
                return (false, "已关闭".to_owned(), false, cfg);
            }
            if let Some(e) = env
                && !e.tmux_available
            {
                return (true, "本机 tmux 未就绪".to_owned(), true, cfg);
            }
            let base = if let Some(distro) = cfg.distribution.as_deref().filter(|d| !d.is_empty()) {
                format!("WSL · {distro}")
            } else if let Some(ver) = env.and_then(|e| e.version.as_deref()).filter(|v| !v.is_empty()) {
                format!("已开启 · {ver}")
            } else {
                "已开启".to_owned()
            };
            let text_sub = if denied > 0 {
                format!("{base} · 排除 {denied} 台")
            } else {
                base
            };
            (true, text_sub, false, cfg)
        });
        let cfg_for_toggle = current_cfg.clone();

        view()
            .flex_col()
            .justify_between()
            .min_h(px(tile_h))
            .px(px(12.0))
            .py(px(8.0))
            .rounded(px(tile_r))
            .bg(p.bg_card)
            .border_1()
            .border_color(p.border)
            .hover(move |s| s.border_color(p.card_hover_border))
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        button()
                            .accessibility_label(Some(SharedString::from("配置本机远程终端")))
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .flex_1()
                            .min_w(px(0.0))
                            .bg(Color::TRANSPARENT)
                            .on_press(move || {
                                ui.send(Action::LoadTerminalEnvironments);
                                ui.dev_drawer.set(Some(DevDrawer::LocalTerminal));
                            })
                            .child(dev_icon(
                                UiIcon::Terminal,
                                14.0,
                                if enabled { p.text_1 } else { p.text_3 },
                                skin,
                            ))
                            .child(
                                text("远程终端")
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(if enabled { p.text_1 } else { p.text_2 }),
                            ),
                    )
                    .child(dev_switch(
                        "切换本机远程终端",
                        move || enabled,
                        false,
                        skin,
                        p,
                        move |next| {
                            ui.send(Action::ConfigureTerminalProvider {
                                directory: cfg_for_toggle.directory.clone(),
                                distribution: cfg_for_toggle.distribution.clone(),
                                enabled: next,
                            });
                            ui.send(Action::SetLocalServiceEnabled {
                                service: AclService::Terminal,
                                enabled: next,
                            });
                        },
                    )),
            )
            .child(
                button()
                    .accessibility_label(Some(SharedString::from(format!("远程终端：{sub}"))))
                    .w_full()
                    .flex_row()
                    .items_center()
                    .bg(Color::TRANSPARENT)
                    .on_press(move || {
                        ui.send(Action::LoadTerminalEnvironments);
                        ui.dev_drawer.set(Some(DevDrawer::LocalTerminal));
                    })
                    .child(
                        tabular_text(sub)
                            .text_size(px(11.5))
                            .font_weight(if warn {
                                FontWeight::MEDIUM
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(if warn { p.amber_ink } else { p.text_2 })
                            .truncate(),
                    ),
            )
            .into_element()
    });

    // Tile 2: 本机开放端口
    let tile_ports = dynamic(move || {
        let (master, serve_cnt, origin_cnt, web_on) = ui.state.with(|s| {
            let m = serve_master_state(s);
            let sc = s
                .host_features
                .as_ref()
                .and_then(|f| f.serve_rules.as_ref())
                .map(Vec::len)
                .unwrap_or(0);
            let oc = local_web_origins(s).len();
            let won = local_web_enabled(s);
            (m, sc, oc, won)
        });
        let enabled = master.effective_enabled() || (web_on && origin_cnt > 0);
        let sub = if !enabled {
            "已关闭".to_owned()
        } else if serve_cnt == 0 && origin_cnt == 0 {
            "未添加目标".to_owned()
        } else if origin_cnt > 0 {
            format!("白名单 {serve_cnt} · 网页源站 {origin_cnt}")
        } else {
            format!("已开放 {serve_cnt} 个端口")
        };

        view()
            .flex_col()
            .justify_between()
            .min_h(px(tile_h))
            .px(px(12.0))
            .py(px(8.0))
            .rounded(px(tile_r))
            .bg(p.bg_card)
            .border_1()
            .border_color(p.border)
            .hover(move |s| s.border_color(p.card_hover_border))
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        button()
                            .accessibility_label(Some(SharedString::from("管理本机开放端口")))
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .flex_1()
                            .min_w(px(0.0))
                            .bg(Color::TRANSPARENT)
                            .on_press(move || ui.dev_drawer.set(Some(DevDrawer::LocalPorts)))
                            .child(dev_icon(
                                UiIcon::HostSliders,
                                14.0,
                                if enabled { p.text_1 } else { p.text_3 },
                                skin,
                            ))
                            .child(
                                text("本机开放端口")
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(if enabled { p.text_1 } else { p.text_2 }),
                            ),
                    )
                    .child(dev_switch(
                        "切换本机开放端口总开关",
                        move || enabled,
                        false,
                        skin,
                        p,
                        move |next| {
                            ui.send(Action::SetLocalServiceEnabled {
                                service: AclService::TcpForward,
                                enabled: next,
                            });
                            if master.has_udp_rules {
                                ui.send(Action::SetLocalServiceEnabled {
                                    service: AclService::UdpForward,
                                    enabled: next,
                                });
                            }
                            if !next && web_on {
                                ui.send(Action::SetLocalServiceEnabled {
                                    service: AclService::Web,
                                    enabled: false,
                                });
                            }
                        },
                    )),
            )
            .child(
                button()
                    .accessibility_label(Some(SharedString::from(format!("本机开放端口：{sub}"))))
                    .w_full()
                    .flex_row()
                    .items_center()
                    .bg(Color::TRANSPARENT)
                    .on_press(move || ui.dev_drawer.set(Some(DevDrawer::LocalPorts)))
                    .child(
                        tabular_text(sub)
                            .text_size(px(11.5))
                            .text_color(p.text_2)
                            .truncate(),
                    ),
            )
            .into_element()
    });

    // Tile 3: 访客链接
    let tile_guests = dynamic(move || {
        let now = now_ms();
        let active_guests = ui.state.with(|s| {
            s.host_features
                .as_ref()
                .and_then(|f| f.guests.as_ref())
                .map(|list| {
                    list.iter()
                        .filter(|g| !g.ended && g.expires_at_unix_ms > now)
                        .count()
                })
                .unwrap_or(0)
        });
        let sub = if active_guests > 0 {
            format!("{active_guests} 个有效")
        } else {
            "暂无有效链接".to_owned()
        };

        button()
            .accessibility_label(Some(SharedString::from(format!("访客链接：{sub}"))))
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .min_h(px(tile_h))
            .px(px(12.0))
            .py(px(8.0))
            .rounded(px(tile_r))
            .bg(p.bg_card)
            .border_1()
            .border_color(p.border)
            .hover(move |s| s.border_color(p.card_hover_border))
            .on_press(move || ui.dev_drawer.set(Some(DevDrawer::LocalGuests)))
            .child(
                view()
                    .flex_col()
                    .justify_between()
                    .gap(px(4.0))
                    .flex_1()
                    .min_w(px(0.0))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(dev_icon(UiIcon::Link, 14.0, p.text_1, skin))
                            .child(
                                text("访客链接")
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text_1),
                            ),
                    )
                    .child(
                        tabular_text(sub)
                            .text_size(px(11.5))
                            .text_color(p.text_2)
                            .truncate(),
                    ),
            )
            .child(dev_icon(UiIcon::ChevronRight, 12.0, p.text_3, skin))
            .into_element()
    });

    view()
        .grid()
        .grid_cols(3u16)
        .gap(px(10.0))
        .child(tile_term)
        .child(tile_ports)
        .child(tile_guests)
        .into_element()
}

// ============================================================================
// L2: Compact Static Hardware Nameplate Cards (NO Eyebrow, ZERO Linkage)
// ============================================================================

fn render_l2_peer_grid(
    ui: Ui,
    online_peers: Memo<Vec<DevHostItem>>,
    unavailable_peers: Memo<Vec<UnavailableHostItem>>,
    peer_cols: Memo<u16>,
    skin: PlatformSkin,
    p: UiPalette,
) -> AnyElement {
    let win = is_win11(skin);
    dynamic(move || {
        let peers = online_peers.get();
        let unavail_empty = unavailable_peers.with(Vec::is_empty);
        if peers.is_empty() {
            let msg = if unavail_empty {
                "暂无可连接的远端开发设备 · 其他成员加入并启用开发能力后会在此显示"
            } else {
                "当前无在线且已开放开发服务的设备 · 可展开下方列表查看详情"
            };
            return view()
                .flex_row()
                .items_center()
                .min_h(px(42.0))
                .px(px(14.0))
                .rounded(px(if win { 8.0 } else { 12.0 }))
                .bg(p.bg_well)
                .border_1()
                .border_color(p.border)
                .child(text(msg).text_size(px(12.5)).text_color(p.text_2))
                .into_element();
        }

        let cols = peer_cols.get();
        let max_slots = if cols >= 3 { 6usize } else { 4usize };
        let overflow = peers.len() > max_slots;
        let shown_len = if overflow {
            max_slots.saturating_sub(1)
        } else {
            peers.len()
        };
        let hidden_cnt = peers.len().saturating_sub(shown_len);
        let secondary = ui.dev_secondary_launcher.get();
        let active_peer_drawer = ui.dev_drawer.with(|d| match d {
            Some(DevDrawer::Peer(id)) => Some(id.clone()),
            _ => None,
        });

        let mut grid = view()
            .grid()
            .grid_cols(cols)
            .gap(px(if cols == 2 { 10.0 } else if win { 12.0 } else { 13.0 }));

        for host in peers.into_iter().take(shown_len) {
            let drawer_on = active_peer_drawer.as_deref() == Some(host.device.id.as_str());
            grid = grid.child(render_l2_peer_card(
                ui,
                host,
                &secondary,
                drawer_on,
                skin,
                p,
            ));
        }

        if overflow {
            let label = format!("+{hidden_cnt} 台设备");
            grid = grid.child(
                button()
                    .accessibility_label(Some(SharedString::from(format!(
                        "查看全部在线设备（{label}）"
                    ))))
                    .flex_row()
                    .items_center()
                    .justify_center()
                    .gap(px(6.0))
                    .min_h(px(if win { 70.0 } else { 78.0 }))
                    .rounded(px(if win { 8.0 } else { 14.0 }))
                    .bg(p.bg_well)
                    .border_1()
                    .border_color(p.border)
                    .hover(move |s| s.bg(p.bg_hover).border_color(p.card_hover_border))
                    .on_press(move || ui.dev_drawer.set(Some(DevDrawer::AllPeers)))
                    .child(
                        tabular_text(label)
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_2),
                    )
                    .child(dev_icon(UiIcon::ChevronRight, 12.0, p.text_2, skin)),
            );
        }

        grid.into_element()
    })
    .into_element()
}

fn render_l2_peer_card(
    ui: Ui,
    host: DevHostItem,
    secondary: &DevSecondaryLauncher,
    drawer_on: bool,
    skin: PlatformSkin,
    p: UiPalette,
) -> AnyElement {
    let win = is_win11(skin);
    let tone = theme_v4::host_tone_for_key(&p, &host.device.id);
    let peer_id = host.device.id.clone();
    let name = peer_display_name(&host.device);

    // 34x34 jewel-tinted hardware chip + bottom-right cutout status LED
    let chip = view()
        .relative()
        .flex_shrink_0()
        .size(px(34.0))
        .rounded(px(if win { 7.0 } else { 9.0 }))
        .bg(tone.bg)
        .border_1()
        .border_color(tone.border)
        .items_center()
        .justify_center()
        .child(dev_icon(UiIcon::Server, 15.0, tone.fg, skin))
        .child(
            view()
                .absolute()
                .right(px(-2.0))
                .bottom(px(-2.0))
                .size(px(9.0))
                .rounded_full()
                .border_2()
                .border_color(p.bg_card)
                .bg(if host.is_relay { p.amber } else { p.green }),
        );

    let mut actions = view().flex_row().flex_shrink_0().items_center().gap(px(3.0));

    if host.caps.term {
        let target_name = name.clone();
        actions = actions.child(
            button()
                .accessibility_label(Some(SharedString::from(format!("打开 {name} 终端"))))
                .flex_row()
                .flex_shrink_0()
                .items_center()
                .gap(px(3.5))
                .h(px(24.0))
                .px(px(7.0))
                .rounded(px(if win { 4.0 } else { 6.0 }))
                .bg(if win { p.bg_card } else { p.bg_well })
                .when(win, |b| {
                    b.border_1()
                        .border_color(p.border_strong)
                        .border_b_color(p.ctrl_border_bottom)
                })
                .hover(move |s| s.bg(p.bg_hover))
                .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                .on_press(move || launch_terminal_action(ui, &target_name, None))
                .child(dev_icon(UiIcon::Terminal, 11.0, p.text_1, skin))
                .child(
                    text("终端")
                        .text_size(px(11.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_1),
                ),
        );
    }

    if !secondary.is_hidden() && host.caps.tcp {
        let sec_label: String = secondary.label().chars().take(10).collect();
        let pid_sec = peer_id.clone();
        let pname_sec = name.clone();
        actions = actions.child(
            button()
                .accessibility_label(Some(SharedString::from(format!(
                    "使用 {} 连接 {name}",
                    secondary.label()
                ))))
                .flex_row()
                .flex_shrink_0()
                .items_center()
                .gap(px(3.5))
                .h(px(24.0))
                .px(px(7.0))
                .rounded(px(if win { 4.0 } else { 6.0 }))
                .bg(if win { p.bg_card } else { p.bg_well })
                .when(win, |b| {
                    b.border_1()
                        .border_color(p.border_strong)
                        .border_b_color(p.ctrl_border_bottom)
                })
                .hover(move |s| s.bg(p.bg_hover))
                .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                .on_press(move || launch_secondary_action(ui, &pid_sec, &pname_sec))
                .child(dev_icon(UiIcon::Code, 11.0, p.text_1, skin))
                .child(
                    text(sec_label)
                        .text_size(px(11.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_1),
                ),
        );
    }

    let pid_drawer = peer_id.clone();
    actions = actions.child(dev_compact_icon_btn(
        UiIcon::MoreH,
        14.0,
        24.0,
        format!("{name} 详情"),
        drawer_on,
        skin,
        p,
        move || ui.dev_drawer.set(Some(DevDrawer::Peer(pid_drawer.clone()))),
    ));

    // Row 2: Path (clickable amber relay badge -> open_diag(Some(id))) + honest telemetry/session count
    let path_el = if host.is_relay {
        let pid_diag = peer_id.clone();
        button()
            .accessibility_label(Some(SharedString::from(format!(
                "查看 {name} 中继体检"
            ))))
            .flex_row()
            .flex_shrink_0()
            .items_center()
            .gap(px(3.0))
            .px(px(6.0))
            .py(px(1.0))
            .rounded_full()
            .bg(p.amber_soft)
            .border_1()
            .border_color(p.amber_border)
            .hover(|s| s.opacity(0.9))
            .on_press(move || ui.open_diag(Some(pid_diag.clone())))
            .child(
                tabular_text(host.route_label.clone())
                    .text_size(px(11.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.amber_ink),
            )
            .child(dev_icon(UiIcon::ChevronRight, 10.0, p.amber_ink, skin))
            .into_element()
    } else {
        tabular_text(host.route_label.clone())
            .text_size(px(11.5))
            .text_color(p.text_2)
            .into_element()
    };

    let summary_txt = if host.workspaces.error.is_some() {
        "终端待检".to_owned()
    } else if host.workspaces.loading {
        "同步中…".to_owned()
    } else if !host.workspaces.workspaces.is_empty() {
        format!("{} 个会话 · 负载 —", host.workspaces.workspaces.len())
    } else {
        "负载 —".to_owned()
    };

    dev_card_surface(skin, p)
        .flex_row()
        .items_center()
        .gap(px(11.0))
        .min_h(px(if win { 70.0 } else { 78.0 }))
        .px(px(if win { 12.0 } else { 13.0 }))
        .py(px(if win { 9.0 } else { 11.0 }))
        .min_w(px(0.0))
        .hover(move |s| s.border_color(p.card_hover_border))
        .child(chip)
        .child(
            view()
                .flex_col()
                .flex_1()
                .min_w(px(0.0))
                .justify_center()
                .gap(px(5.0))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(6.0))
                        .min_w(px(0.0))
                        .child(
                            text(name)
                                .text_size(px(if win { 13.5 } else { 13.0 }))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_1)
                                .truncate(),
                        )
                        .child(actions),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .min_w(px(0.0))
                        .child(path_el)
                        .child(text("·").text_size(px(11.0)).text_color(p.text_3))
                        .child(
                            tabular_text(summary_txt)
                                .text_size(px(11.0))
                                .text_color(if host.workspaces.error.is_some() {
                                    p.amber_ink
                                } else {
                                    p.text_3
                                })
                                .truncate(),
                        ),
                ),
        )
        .into_element()
}

// ============================================================================
// L3: Standalone 「会话」 Wall (Strictly titled "会话", ZERO L2 Linkage)
// ============================================================================

fn render_l3_sessions(
    ui: Ui,
    online_peers: Memo<Vec<DevHostItem>>,
    all_sessions: Memo<Vec<SessionCardItem>>,
    session_cols: Memo<u16>,
    confirm_kill_ws: Signal<Option<(String, String)>>,
    skin: PlatformSkin,
    p: UiPalette,
) -> AnyElement {
    let win = is_win11(skin);
    let has_term_peers = computed(move || online_peers.with(|list| list.iter().any(|h| h.caps.term)));

    let sec_head = dynamic(move || {
        let count = all_sessions.with(Vec::len);
        let can_create = has_term_peers.get();
        let mut left = view().flex_row().items_center().gap(px(7.0)).child(
            text("会话")
                .text_size(px(13.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text_1),
        );
        if count > 0 {
            left = left.child(
                view()
                    .px(px(7.0))
                    .py(px(1.0))
                    .rounded_full()
                    .bg(if win { p.bg_subtle } else { p.bg_well })
                    .child(
                        tabular_text(count.to_string())
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_2),
                    ),
            );
        }
        view()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .min_h(px(24.0))
            .child(left)
            .child(dev_hd_action_btn(
                "+ 新建",
                !can_create,
                skin,
                p,
                move || ui.dev_drawer.set(Some(DevDrawer::NewSession(None))),
            ))
            .into_element()
    });

    let body = dynamic(move || {
        let sessions = all_sessions.get();
        if sessions.is_empty() {
            let can_create = has_term_peers.get();
            // Quiet solid single-line zero-state bar (NO dashed empty box!)
            return view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .h(px(42.0))
                .px(px(14.0))
                .rounded(px(if win { 8.0 } else { 12.0 }))
                .bg(p.bg_well)
                .border_1()
                .border_color(p.border)
                .child(
                    text("暂无运行中的会话")
                        .text_size(px(12.5))
                        .text_color(p.text_2),
                )
                .child(dev_hd_action_btn(
                    "+ 新建会话",
                    !can_create,
                    skin,
                    p,
                    move || ui.dev_drawer.set(Some(DevDrawer::NewSession(None))),
                ))
                .into_element();
        }

        let cols = session_cols.get();
        let max_slots = if cols >= 4 { 8usize } else { 4usize };
        let overflow = sessions.len() > max_slots;
        let shown_len = if overflow {
            max_slots.saturating_sub(1)
        } else {
            sessions.len()
        };
        let hidden_cnt = sessions.len().saturating_sub(shown_len);
        let confirming = confirm_kill_ws.get();

        let mut grid = view().grid().grid_cols(cols).gap(px(10.0));
        for item in sessions.into_iter().take(shown_len) {
            let is_cf = confirming
                .as_ref()
                .is_some_and(|(pid, ws)| pid == &item.peer_id && ws == &item.workspace);
            grid = grid.child(render_l3_session_card(
                ui,
                item,
                is_cf,
                confirm_kill_ws,
                skin,
                p,
            ));
        }

        if overflow {
            let label = format!("+{hidden_cnt} 个会话");
            grid = grid.child(
                button()
                    .accessibility_label(Some(SharedString::from(format!(
                        "查看全部会话（{label}）"
                    ))))
                    .flex_row()
                    .items_center()
                    .justify_center()
                    .gap(px(6.0))
                    .h(px(if win { 58.0 } else { 64.0 }))
                    .rounded(px(if win { 8.0 } else { 12.0 }))
                    .bg(p.bg_well)
                    .border_1()
                    .border_color(p.border)
                    .hover(move |s| s.bg(p.bg_hover).border_color(p.card_hover_border))
                    .on_press(move || ui.dev_drawer.set(Some(DevDrawer::AllSessions)))
                    .child(
                        tabular_text(label)
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_2),
                    )
                    .child(dev_icon(UiIcon::ChevronRight, 12.0, p.text_2, skin)),
            );
        }

        grid.into_element()
    });

    view()
        .flex_col()
        .gap(px(8.0))
        .child(sec_head)
        .child(body)
        .into_element()
}

fn render_l3_session_card(
    ui: Ui,
    item: SessionCardItem,
    is_confirming: bool,
    confirm_kill_ws: Signal<Option<(String, String)>>,
    skin: PlatformSkin,
    p: UiPalette,
) -> AnyElement {
    let win = is_win11(skin);
    let card_h = if win { 58.0 } else { 64.0 };
    let card_r = if win { 8.0 } else { 12.0 };

    if is_confirming {
        let peer_kill = item.peer_id.clone();
        let ws_kill = item.workspace.clone();
        let ws_label = item.workspace.clone();
        return view()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(6.0))
            .h(px(card_h))
            .px(px(10.0))
            .rounded(px(card_r))
            .bg(p.red_soft)
            .border_1()
            .border_color(p.red_border)
            .min_w(px(0.0))
            .child(
                tabular_text(ws_label)
                    .text_size(px(11.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.red_ink)
                    .truncate(),
            )
            .child(
                view()
                    .flex_row()
                    .flex_shrink_0()
                    .items_center()
                    .gap(px(4.0))
                    .child(
                        button()
                            .accessibility_label(Some(SharedString::from("取消结束会话")))
                            .h(px(24.0))
                            .px(px(8.0))
                            .rounded(px(5.0))
                            .bg(p.bg_card)
                            .border_1()
                            .border_color(p.border_strong)
                            .hover(move |s| s.bg(p.bg_hover))
                            .on_press(move || confirm_kill_ws.set(None))
                            .child(
                                text("取消")
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_1),
                            ),
                    )
                    .child(
                        button()
                            .accessibility_label(Some(SharedString::from(format!(
                                "确认结束会话 {}",
                                item.workspace
                            ))))
                            .h(px(24.0))
                            .px(px(8.0))
                            .rounded(px(5.0))
                            .bg(p.red)
                            .hover(|s| s.opacity(0.9))
                            .on_press(move || {
                                ui.send(Action::EndTerminalWorkspace {
                                    peer: peer_kill.clone(),
                                    workspace: ws_kill.clone(),
                                });
                                ui.show_toast(format!("已请求结束远端会话「{ws_kill}」"));
                                confirm_kill_ws.set(None);
                            })
                            .child(
                                text("确认结束")
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.on_red),
                            ),
                    ),
            )
            .into_element();
    }

    let tone = theme_v4::host_tone_for_key(&p, &item.peer_id);
    let attach_peer = item.peer_name.clone();
    let attach_ws = item.workspace.clone();
    let copy_peer = item.peer_name.clone();
    let copy_ws = item.workspace.clone();
    let kill_peer = item.peer_id.clone();
    let kill_ws = item.workspace.clone();

    dev_card_surface(skin, p)
        .flex_row()
        .items_center()
        .gap(px(9.0))
        .h(px(card_h))
        .px(px(10.0))
        .rounded(px(card_r))
        .min_w(px(0.0))
        .hover(move |s| s.bg(p.bg_hover).border_color(p.card_hover_border))
        .child(
            button()
                .accessibility_label(Some(SharedString::from(format!(
                    "接回 {} 会话 {}",
                    item.peer_name, item.workspace
                ))))
                .flex_row()
                .items_center()
                .gap(px(9.0))
                .flex_1()
                .min_w(px(0.0))
                .h_full()
                .bg(Color::TRANSPARENT)
                .on_press(move || launch_terminal_action(ui, &attach_peer, Some(&attach_ws)))
                // 34x28 jewel-tinted console emblem
                .child(
                    view()
                        .flex_shrink_0()
                        .w(px(34.0))
                        .h(px(28.0))
                        .rounded(px(if win { 6.0 } else { 7.5 }))
                        .bg(tone.bg)
                        .border_1()
                        .border_color(tone.border)
                        .items_center()
                        .justify_center()
                        .child(dev_icon(UiIcon::Terminal, 14.0, tone.fg, skin)),
                )
                .child(
                    view()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.0))
                        .gap(px(4.0))
                        .child(
                            tabular_text(item.workspace.clone())
                                .text_size(px(if win { 13.0 } else { 12.5 }))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_1)
                                .truncate(),
                        )
                        .child(
                            view()
                                .flex_row()
                                .self_start()
                                .items_center()
                                .gap(px(5.0))
                                .h(px(18.0))
                                .px(px(7.0))
                                .rounded_full()
                                .bg(tone.pill_bg)
                                .max_w(relative(1.0))
                                .child(
                                    view()
                                        .size(px(5.0))
                                        .flex_shrink_0()
                                        .rounded_full()
                                        .bg(if item.is_relay { p.amber } else { p.green }),
                                )
                                .child(
                                    text(item.peer_name.clone())
                                        .text_size(px(10.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(tone.fg)
                                        .truncate(),
                                ),
                        ),
                ),
        )
        .child(
            view()
                .flex_row()
                .flex_shrink_0()
                .items_center()
                .gap(px(2.0))
                .child(dev_compact_icon_btn(
                    UiIcon::Copy,
                    12.0,
                    22.0,
                    format!("复制 {} 接入命令", item.workspace),
                    false,
                    skin,
                    p,
                    move || {
                        let cmd = terminal_launch::ssh_command_string(&copy_peer, Some(&copy_ws));
                        let _ = set_clipboard_text(cmd.clone());
                        ui.show_toast(format!("已复制：{cmd}"));
                    },
                ))
                .child(dev_compact_icon_btn(
                    UiIcon::Close,
                    10.0,
                    22.0,
                    format!("结束会话 {}", item.workspace),
                    false,
                    skin,
                    p,
                    move || {
                        confirm_kill_ws.set(Some((kill_peer.clone(), kill_ws.clone())));
                    },
                )),
        )
        .into_element()
}

// ============================================================================
// L4-Left: Port Mapping Panel (Max 5 rows + 查看全部, Tunnel Capsule + Switch)
// ============================================================================

fn render_l4_forwards_panel(
    ui: Ui,
    online_peers: Memo<Vec<DevHostItem>>,
    forwards: Memo<Vec<UnifiedForwardItem>>,
    paused_rev: Signal<u64>,
    skin: PlatformSkin,
    p: UiPalette,
) -> View {
    let win = is_win11(skin);
    let can_add = computed(move || {
        online_peers.with(|list| list.iter().any(|h| h.caps.tcp || h.caps.udp))
    });

    let header = dynamic(move || {
        let active_cnt = forwards.with(|list| list.iter().filter(|f| f.active).count());
        let at_cap = active_cnt >= MAX_ACTIVE_FORWARDS;
        view()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .min_h(px(if win { 36.0 } else { 40.0 }))
            .px(px(12.0))
            .py(px(6.0))
            .border_b_1()
            .border_b_color(if win {
                theme_v4::fluent_divider_color(p)
            } else {
                p.border
            })
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(7.0))
                    .child(
                        text("端口映射")
                            .text_size(px(13.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text_1),
                    )
                    .child(
                        view()
                            .px(px(7.0))
                            .py(px(1.0))
                            .rounded_full()
                            .bg(if at_cap {
                                p.amber_soft
                            } else if win {
                                p.bg_subtle
                            } else {
                                p.bg_well
                            })
                            .child(
                                tabular_text(format!("活跃 {active_cnt}/{MAX_ACTIVE_FORWARDS}"))
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if at_cap { p.amber_ink } else { p.text_2 }),
                            ),
                    ),
            )
            .child(dev_hd_action_btn(
                "+ 添加",
                !can_add.get(),
                skin,
                p,
                move || ui.dev_drawer.set(Some(DevDrawer::EditForward(None))),
            ))
            .into_element()
    });

    let body = dynamic(move || {
        let list = forwards.get();
        if list.is_empty() {
            return view()
                .flex_row()
                .items_center()
                .min_h(px(48.0))
                .px(px(14.0))
                .child(
                    text("暂无端口映射 · 仅绑定本机 127.0.0.1")
                        .text_size(px(12.0))
                        .text_color(p.text_3),
                )
                .into_element();
        }

        let total = list.len();
        let active_cnt = list.iter().filter(|f| f.active).count();
        let has_more = total > 5;
        let mut col = view().flex_col().flex_1().min_w(px(0.0));

        for (idx, item) in list.into_iter().take(5).enumerate() {
            let peer_str = item.peer.to_string();
            let peer_name = ui
                .state
                .with_untracked(|s| ssh_target_for_peer(s, &peer_str));
            let lport = short_target_port(&item.bind_addr);
            let rport = short_target_port(&item.target);
            let copy_addr = format!("127.0.0.1:{lport}");
            let is_active = item.active;
            let dot_color = if item.last_error.is_some() {
                p.amber
            } else if is_active {
                p.green
            } else {
                p.dot_offline
            };
            let rule_for_toggle = item.clone();
            let edit_id = item.id.clone();

            let mut row = view()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .h(px(44.0))
                .px(px(12.0))
                .min_w(px(0.0))
                .when(idx > 0, |v| v.border_t_1().border_t_color(p.border))
                .hover(move |s| s.bg(p.bg_subtle))
                // Recessed tunnel capsule
                .child(
                    button()
                        .accessibility_label(Some(SharedString::from(format!(
                            "复制本机地址 {copy_addr}"
                        ))))
                        .flex_row()
                        .flex_shrink_0()
                        .items_center()
                        .gap(px(5.0))
                        .h(px(25.0))
                        .px(px(8.0))
                        .rounded(px(if win { 5.0 } else { 6.5 }))
                        .bg(p.bg_well)
                        .when(win, |b| b.border_1().border_color(p.border))
                        .when(!is_active, |b| b.opacity(0.62))
                        .hover(move |s| s.bg(p.bg_hover))
                        .on_press(move || {
                            let _ = set_clipboard_text(copy_addr.clone());
                            ui.show_toast(format!(
                                "已复制本机地址：{copy_addr}{}",
                                if is_active { "" } else { "（当前已暂停）" }
                            ));
                        })
                        .child(
                            view()
                                .size(px(5.0))
                                .flex_shrink_0()
                                .rounded_full()
                                .bg(dot_color),
                        )
                        .child(
                            tabular_text(format!(":{lport} → {peer_name}:{rport}"))
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_1),
                        ),
                );

            if item.protocol == ForwardProtocol::Udp {
                row = row.child(
                    view()
                        .flex_shrink_0()
                        .px(px(5.0))
                        .py(px(1.0))
                        .rounded(px(4.0))
                        .bg(p.amber_soft)
                        .child(
                            text("UDP")
                                .text_size(px(9.5))
                                .font_weight(FontWeight::BOLD)
                                .text_color(p.amber_ink),
                        ),
                );
            }

            let label_text = if let Some(err) = item.last_error.as_deref() {
                crate::sanitize_diagnostic_text(err)
            } else {
                item.target.clone()
            };
            let has_err = item.last_error.is_some();

            row = row
                .child(
                    text(label_text)
                        .flex_1()
                        .min_w(px(0.0))
                        .text_size(px(11.5))
                        .font_weight(if has_err {
                            FontWeight::MEDIUM
                        } else {
                            FontWeight::NORMAL
                        })
                        .text_color(if has_err { p.amber_ink } else { p.text_2 })
                        .when(!is_active && !has_err, |t| t.opacity(0.6))
                        .truncate(),
                )
                .child(
                    view()
                        .flex_row()
                        .flex_shrink_0()
                        .items_center()
                        .gap(px(4.0))
                        .child(dev_switch(
                            "切换端口映射",
                            move || is_active,
                            false,
                            skin,
                            p,
                            move |next| {
                                if !next {
                                    record_paused_forward(PausedForwardRule {
                                        id: rule_for_toggle.id.clone(),
                                        peer: rule_for_toggle.peer,
                                        bind_addr: rule_for_toggle.bind_addr.clone(),
                                        target: rule_for_toggle.target.clone(),
                                        protocol: rule_for_toggle.protocol,
                                    });
                                    ui.send(Action::StopForward {
                                        id: rule_for_toggle.id.clone(),
                                    });
                                    paused_rev.update(|n| *n = n.wrapping_add(1));
                                    ui.show_toast(format!(
                                        "已暂停本机 {} 映射",
                                        rule_for_toggle.bind_addr
                                    ));
                                } else {
                                    if active_cnt >= MAX_ACTIVE_FORWARDS {
                                        ui.show_toast(
                                            "已达 8 条活跃映射上限，请先关闭其他通道".into(),
                                        );
                                        return;
                                    }
                                    let _ = remove_paused_forward(&rule_for_toggle.id);
                                    ui.send(Action::StartForward {
                                        peer: rule_for_toggle.peer,
                                        bind_addr: rule_for_toggle.bind_addr.clone(),
                                        target: rule_for_toggle.target.clone(),
                                        protocol: rule_for_toggle.protocol,
                                    });
                                    paused_rev.update(|n| *n = n.wrapping_add(1));
                                }
                            },
                        ))
                        .child(dev_compact_icon_btn(
                            UiIcon::MoreH,
                            13.0,
                            24.0,
                            "编辑端口映射",
                            false,
                            skin,
                            p,
                            move || {
                                ui.dev_drawer
                                    .set(Some(DevDrawer::EditForward(Some(edit_id.clone()))))
                            },
                        )),
                );

            col = col.child(row);
        }

        if has_more {
            col = col.child(
                button()
                    .accessibility_label(Some(SharedString::from(format!(
                        "查看全部 {total} 条映射"
                    ))))
                    .w_full()
                    .h(px(34.0))
                    .flex_row()
                    .items_center()
                    .justify_center()
                    .gap(px(4.0))
                    .border_t_1()
                    .border_t_color(if win {
                        theme_v4::fluent_divider_color(p)
                    } else {
                        p.border
                    })
                    .bg(Color::TRANSPARENT)
                    .hover(move |s| s.bg(p.bg_subtle))
                    .on_press(move || ui.dev_drawer.set(Some(DevDrawer::AllForwards)))
                    .child(
                        tabular_text(format!("查看全部 {total} 条映射"))
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_2),
                    )
                    .child(dev_icon(UiIcon::ChevronRight, 11.0, p.text_2, skin)),
            );
        }

        col.into_element()
    });

    dev_card_surface(skin, p)
        .flex_col()
        .overflow_hidden()
        .child(header)
        .child(body)
}

// ============================================================================
// L4-Right: Quick Intranet Services (34px Jump-Node Omnibar + 4-row Bookmarks)
// ============================================================================

#[allow(clippy::too_many_arguments)]
fn render_l4_web_panel(
    ui: Ui,
    online_peers: Memo<Vec<DevHostItem>>,
    omni_via_peer: Signal<String>,
    omni_via_picker_open: Signal<bool>,
    omni_url_draft: Signal<String>,
    show_all_bookmarks: Signal<bool>,
    skin: PlatformSkin,
    p: UiPalette,
) -> View {
    let win = is_win11(skin);
    let web_peers = computed(move || {
        online_peers.with(|list| {
            list.iter()
                .filter(|h| h.caps.web)
                .map(|h| (h.device.id.clone(), peer_display_name(&h.device)))
                .collect::<Vec<_>>()
        })
    });

    let effective_via = computed(move || {
        let peers = web_peers.get();
        let current = omni_via_peer.get();
        if let Some(found) = peers.iter().find(|(id, _)| *id == current) {
            Some(found.clone())
        } else {
            peers.into_iter().next()
        }
    });

    let launch_omni: Rc<dyn Fn()> = Rc::new(move || {
        let Some((peer_id, peer_name)) = effective_via.get_untracked() else {
            ui.show_toast("当前无可用的跳板节点".into());
            return;
        };
        let raw = omni_url_draft.get_untracked();
        let Some(url) = normalize_web_url(&raw) else {
            ui.show_toast("请输入端口（如 :3000）或有效 HTTP(S) 内网地址".into());
            return;
        };
        ui.send(Action::OpenWebProxy {
            peer: peer_id,
            url: url.clone(),
        });
        ui.show_toast(format!(
            "正在经由 {peer_name} 建立隔离回环代理：{}",
            short_web_display(&url)
        ));
    });

    let header = dynamic(move || {
        let count = ui.dev_web_bookmarks.with(Vec::len);
        let has_web = !web_peers.with(Vec::is_empty);
        let mut left = view().flex_row().items_center().gap(px(7.0)).child(
            text("快速内网服务")
                .text_size(px(13.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text_1),
        );
        if count > 0 {
            left = left.child(
                view()
                    .px(px(7.0))
                    .py(px(1.0))
                    .rounded_full()
                    .bg(if win { p.bg_subtle } else { p.bg_well })
                    .child(
                        tabular_text(count.to_string())
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_2),
                    ),
            );
        }
        view()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .min_h(px(if win { 36.0 } else { 40.0 }))
            .px(px(12.0))
            .py(px(6.0))
            .border_b_1()
            .border_b_color(if win {
                theme_v4::fluent_divider_color(p)
            } else {
                p.border
            })
            .child(left)
            .child(dev_hd_action_btn("+ 添加", !has_web, skin, p, move || {
                ui.dev_drawer.set(Some(DevDrawer::EditBookmark(None)));
            }))
            .into_element()
    });

    let launch_submit = launch_omni.clone();
    let launch_go = launch_omni.clone();

    let omnibar = view()
        .flex_col()
        .gap(px(6.0))
        .px(px(11.0))
        .pt(px(9.0))
        .pb(px(6.0))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .h(px(34.0))
                .p(px(3.0))
                .rounded(px(if win { 6.0 } else { 9.0 }))
                .bg(p.bg_well)
                .border_1()
                .border_color(p.border)
                .child(dynamic(move || {
                    let via = effective_via.get();
                    let label = match &via {
                        Some((_, name)) => format!("经由 {name}"),
                        None => "无可用节点".to_owned(),
                    };
                    let multi = web_peers.with(|v| v.len() > 1);
                    button()
                        .accessibility_label(Some(SharedString::from(format!(
                            "选择跳板节点：{label}"
                        ))))
                        .disabled(!multi)
                        .flex_row()
                        .flex_shrink_0()
                        .items_center()
                        .gap(px(3.0))
                        .h(px(26.0))
                        .max_w(px(118.0))
                        .px(px(7.0))
                        .rounded(px(if win { 4.0 } else { 6.0 }))
                        .bg(p.bg_card)
                        .border_1()
                        .border_color(p.border)
                        .hover(move |s| s.bg(p.bg_hover))
                        .on_press(move || omni_via_picker_open.update(|v| *v = !*v))
                        .child(
                            text(label)
                                .text_size(px(11.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_1)
                                .truncate(),
                        )
                        .child(multi.then(|| dev_icon(UiIcon::ChevronDown, 10.0, p.text_3, skin)))
                        .into_element()
                }))
                .child(
                    input()
                        .label("内网服务地址")
                        .placeholder(":3000 或 http://192.168.1.1")
                        .value(move || omni_url_draft.get())
                        .on_change(move |v: &str| omni_url_draft.set(v.to_owned()))
                        .on_submit(move |_: &str| launch_submit())
                        .flex_1()
                        .min_w(px(0.0))
                        .h(px(26.0))
                        .px(px(6.0))
                        .bg(Color::TRANSPARENT)
                        .text_size(px(12.0))
                        .text_color(p.text_1),
                )
                .child(dynamic(move || {
                    let enabled = effective_via.with(Option::is_some);
                    let go = launch_go.clone();
                    button()
                        .accessibility_label(Some(SharedString::from("经选定节点打开内网服务")))
                        .disabled(!enabled)
                        .flex_shrink_0()
                        .size(px(26.0))
                        .rounded(px(if win { 4.0 } else { 6.0 }))
                        .bg(p.accent)
                        .hover(move |s| s.bg(p.accent_hover))
                        .disabled_style(|s| s.opacity(0.36))
                        .items_center()
                        .justify_center()
                        .on_press(move || go())
                        .child(dev_icon(UiIcon::ChevronRight, 13.0, p.on_accent, skin))
                        .into_element()
                })),
        )
        .child(when(omni_via_picker_open, move || {
            dynamic(move || {
                let peers = web_peers.get();
                let current_id = effective_via.with(|v| v.as_ref().map(|(id, _)| id.clone()));
                peers.into_iter().fold(
                    view().flex_row().flex_wrap().gap(px(5.0)),
                    |row, (id, name)| {
                        let sel = current_id.as_deref() == Some(id.as_str());
                        row.child(dev_chip_btn(name, sel, false, p, move || {
                            omni_via_peer.set(id.clone());
                            omni_via_picker_open.set(false);
                        }))
                    },
                )
            })
        }));

    let bookmark_list = dynamic(move || {
        let bookmarks = ui.dev_web_bookmarks.get();
        if bookmarks.is_empty() {
            return view()
                .flex_row()
                .items_center()
                .min_h(px(44.0))
                .px(px(14.0))
                .child(
                    text("输入端口或内网地址经节点直开，不占本地端口")
                        .text_size(px(12.0))
                        .text_color(p.text_3),
                )
                .into_element();
        }

        let expanded = show_all_bookmarks.get();
        let total = bookmarks.len();
        let limit = if expanded { total } else { 4usize };
        let mut col = view().flex_col().flex_1().min_w(px(0.0));

        for (idx, bm) in bookmarks.into_iter().take(limit).enumerate() {
            let (peer_name, is_online, web_open) = ui.state.with(|s| {
                let dev = s.devices.iter().find(|d| d.id == bm.peer);
                let name = dev
                    .map(peer_display_name)
                    .unwrap_or_else(|| crate::short_id(&bm.peer).to_owned());
                let Some(device) = dev else {
                    return (name, false, false);
                };
                let (raw_route, connected, _) = crate::devices_v3::device_connection(s, device);
                let online = connected || raw_route == "链路状态未报告";
                let web_ok = remote_service_usable(s, device, AclService::Web);
                (name, online, web_ok)
            });

            let disabled = !is_online || !web_open;
            let status_tag = if !is_online {
                Some("节点离线")
            } else if !web_open {
                Some("未开放")
            } else {
                None
            };
            let tone = theme_v4::host_tone_for_key(&p, &bm.id);
            let title_display = if bm.title.trim().is_empty() {
                short_web_display(&bm.url)
            } else {
                bm.title.clone()
            };
            let mono = badge_monogram(&bm.title, &bm.url);
            let sub_text = format!("{peer_name} · {}", short_web_display(&bm.url));
            let bm_peer_open = bm.peer.clone();
            let bm_url_open = bm.url.clone();
            let bm_title_open = title_display.clone();
            let bm_peer_name_open = peer_name.clone();
            let bm_id_edit = bm.id.clone();

            col = col.child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .h(px(44.0))
                    .px(px(12.0))
                    .min_w(px(0.0))
                    .when(idx > 0, |v| v.border_t_1().border_t_color(p.border))
                    .hover(move |s| s.bg(p.bg_subtle))
                    .child(
                        button()
                            .accessibility_label(Some(SharedString::from(format!(
                                "打开内网服务 {title_display}"
                            ))))
                            .flex_row()
                            .items_center()
                            .gap(px(10.0))
                            .flex_1()
                            .min_w(px(0.0))
                            .h_full()
                            .bg(Color::TRANSPARENT)
                            .when(disabled, |b| b.opacity(0.5))
                            .on_press(move || {
                                if !is_online {
                                    ui.show_toast(format!(
                                        "{bm_peer_name_open} 当前离线，点 ••• 可切换跳板节点"
                                    ));
                                } else if !web_open {
                                    ui.show_toast(format!(
                                        "{bm_peer_name_open} 未开放内网网页访问"
                                    ));
                                } else {
                                    ui.send(Action::OpenWebProxy {
                                        peer: bm_peer_open.clone(),
                                        url: bm_url_open.clone(),
                                    });
                                    ui.show_toast(format!(
                                        "正在经由 {bm_peer_name_open} 打开「{bm_title_open}」…"
                                    ));
                                }
                            })
                            .child(
                                view()
                                    .flex_shrink_0()
                                    .size(px(28.0))
                                    .rounded(px(if win { 6.0 } else { 8.0 }))
                                    .bg(if disabled { p.bg_subtle } else { tone.bg })
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        text(mono)
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(if disabled { p.text_3 } else { tone.fg }),
                                    ),
                            )
                            .child(
                                view()
                                    .flex_col()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .gap(px(1.5))
                                    .child(
                                        text(title_display)
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.text_1)
                                            .truncate(),
                                    )
                                    .child(
                                        tabular_text(sub_text)
                                            .text_size(px(11.0))
                                            .text_color(p.text_2)
                                            .truncate(),
                                    ),
                            ),
                    )
                    .child(
                        view()
                            .flex_row()
                            .flex_shrink_0()
                            .items_center()
                            .gap(px(4.0))
                            .child(match status_tag {
                                Some(tag) => view()
                                    .px(px(6.0))
                                    .py(px(2.0))
                                    .rounded_full()
                                    .bg(p.bg_well)
                                    .child(
                                        text(tag)
                                            .text_size(px(10.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text_2),
                                    )
                                    .into_element(),
                                None => dev_icon(UiIcon::Globe, 12.0, p.text_3, skin),
                            })
                            .child(dev_compact_icon_btn(
                                UiIcon::MoreH,
                                13.0,
                                24.0,
                                "编辑内网服务书签",
                                false,
                                skin,
                                p,
                                move || {
                                    ui.dev_drawer.set(Some(DevDrawer::EditBookmark(Some(
                                        bm_id_edit.clone(),
                                    ))))
                                },
                            )),
                    ),
            );
        }

        if total > 4 {
            let toggle_txt = if expanded {
                "收起服务列表".to_owned()
            } else {
                format!("查看全部 {total} 项服务")
            };
            col = col.child(
                button()
                    .accessibility_label(Some(SharedString::from(toggle_txt.clone())))
                    .w_full()
                    .h(px(34.0))
                    .flex_row()
                    .items_center()
                    .justify_center()
                    .gap(px(4.0))
                    .border_t_1()
                    .border_t_color(if win {
                        theme_v4::fluent_divider_color(p)
                    } else {
                        p.border
                    })
                    .bg(Color::TRANSPARENT)
                    .hover(move |s| s.bg(p.bg_subtle))
                    .on_press(move || show_all_bookmarks.update(|v| *v = !*v))
                    .child(
                        tabular_text(toggle_txt)
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_2),
                    ),
            );
        }

        col.into_element()
    });

    dev_card_surface(skin, p)
        .flex_col()
        .overflow_hidden()
        .child(header)
        .child(omnibar)
        .child(bookmark_list)
}

// ============================================================================
// L5: Collapsed Offline / Unavailable Bar
// ============================================================================

fn render_l5_unavailable_bar(
    ui: Ui,
    unavailable_peers: Memo<Vec<UnavailableHostItem>>,
    offline_open: Signal<bool>,
    skin: PlatformSkin,
    p: UiPalette,
) -> AnyElement {
    let win = is_win11(skin);
    dynamic(move || {
        let items = unavailable_peers.get();
        let count = items.len();
        let names = items
            .iter()
            .map(|item| peer_display_name(&item.device))
            .collect::<Vec<_>>()
            .join("、");
        let open = offline_open.get();
        let summary = format!("离线或未开放开发服务 ({count}) · {names}");

        let mut card = dev_card_surface(skin, p).flex_col().overflow_hidden().child(
            button()
                .accessibility_label(Some(SharedString::from(summary.clone())))
                .w_full()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .min_h(px(42.0))
                .px(px(14.0))
                .py(px(7.0))
                .bg(Color::TRANSPARENT)
                .hover(move |s| s.bg(p.bg_subtle))
                .on_press(move || offline_open.update(|v| *v = !*v))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .child(
                            view()
                                .size(px(7.0))
                                .flex_shrink_0()
                                .rounded_full()
                                .bg(p.dot_offline),
                        )
                        .child(
                            tabular_text(summary)
                                .text_size(px(12.5))
                                .text_color(p.text_2)
                                .truncate(),
                        ),
                )
                .child(dev_icon(
                    if open {
                        UiIcon::ChevronDown
                    } else {
                        UiIcon::ChevronRight
                    },
                    12.0,
                    p.text_3,
                    skin,
                )),
        );

        if open {
            for item in items {
                let name = peer_display_name(&item.device);
                let pid = item.device.id.clone();
                card = card.child(
                    button()
                        .accessibility_label(Some(SharedString::from(format!("查看 {name} 详情"))))
                        .w_full()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(10.0))
                        .min_h(px(if win { 44.0 } else { 42.0 }))
                        .px(px(14.0))
                        .py(px(7.0))
                        .border_t_1()
                        .border_t_color(if win {
                        theme_v4::fluent_divider_color(p)
                    } else {
                        p.border
                    })
                        .bg(Color::TRANSPARENT)
                        .hover(move |s| s.bg(p.bg_subtle))
                        .on_press(move || ui.dev_drawer.set(Some(DevDrawer::Peer(pid.clone()))))
                        .child(
                            view()
                                .flex_col()
                                .gap(px(2.0))
                                .flex_1()
                                .min_w(px(0.0))
                                .child(
                                    text(name)
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.text_1),
                                )
                                .child(
                                    text(item.reason)
                                        .text_size(px(11.5))
                                        .text_color(p.text_3),
                                ),
                        )
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap(px(4.0))
                                .child(text("详情").text_size(px(11.5)).text_color(p.text_2))
                                .child(dev_icon(UiIcon::ChevronRight, 11.0, p.text_3, skin)),
                        ),
                );
            }
        }

        card.into_element()
    })
    .into_element()
}

// ============================================================================
// Unified Launcher Picker Modal (Terminal + Secondary Tool + Custom Template)
// ============================================================================

fn render_launcher_picker_modal(
    ui: Ui,
    open: Signal<bool>,
    skin: PlatformSkin,
    p: UiPalette,
) -> AnyElement {
    let initial = ui.dev_secondary_launcher.get_untracked();
    let (init_label, init_tpl) = match &initial {
        DevSecondaryLauncher::Custom { label, template } => (label.clone(), template.clone()),
        _ => (
            "Neovim".to_owned(),
            "ssh -p {port} 127.0.0.1".to_owned(),
        ),
    };
    let custom_mode = signal(matches!(initial, DevSecondaryLauncher::Custom { .. }));
    let custom_label = signal(init_label);
    let custom_template = signal(init_tpl);
    let custom_error = signal(Option::<String>::None);

    let save_custom: Rc<dyn Fn()> = Rc::new(move || {
        let lbl = custom_label.get_untracked().trim().to_owned();
        let tpl = custom_template.get_untracked().trim().to_owned();
        if let Err(err) = terminal_launch::validate_custom_secondary_template(&tpl) {
            custom_error.set(Some(err.clone()));
            ui.show_toast(err);
            return;
        }
        let launcher = DevSecondaryLauncher::Custom {
            label: if lbl.is_empty() {
                "自定义".to_owned()
            } else {
                lbl
            },
            template: tpl,
        };
        ui.set_dev_secondary_launcher(launcher);
        ui.show_toast("已保存自定义设备快捷入口".into());
        custom_error.set(None);
        open.set(false);
    });

    let save_custom_when = save_custom.clone();
    let body = view()
        .flex_col()
        .gap(px(14.0))
        .child(
            view()
                .flex_col()
                .gap(px(8.0))
                .child(
                    text("1. 默认外部终端（「终端」按钮与会话接回）")
                        .text_size(px(12.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_2),
                )
                .child(dynamic(move || {
                    let cur = ui.preferred_terminal.get();
                    TERMINAL_APP_OPTIONS.iter().fold(
                        view().flex_row().flex_wrap().gap(px(6.0)),
                        |row, (key, label)| {
                            let selected = cur == *key;
                            let k = (*key).to_owned();
                            row.child(dev_chip_btn(*label, selected, false, p, move || {
                                ui.set_preferred_terminal(k.clone());
                            }))
                        },
                    )
                })),
        )
        .child(
            view()
                .flex_col()
                .gap(px(8.0))
                .child(
                    text("2. 设备卡片第二快捷入口（自动复用 :22 隧道）")
                        .text_size(px(12.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_2),
                )
                .child(dynamic(move || {
                    let cur = ui.dev_secondary_launcher.get();
                    let is_custom = custom_mode.get()
                        || matches!(cur, DevSecondaryLauncher::Custom { .. });
                    let presets: [(&str, Option<DevSecondaryLauncher>); 6] = [
                        ("VS Code", Some(DevSecondaryLauncher::VsCode)),
                        ("Cursor", Some(DevSecondaryLauncher::Cursor)),
                        ("Zed", Some(DevSecondaryLauncher::Zed)),
                        ("Windsurf", Some(DevSecondaryLauncher::Windsurf)),
                        ("自定义", None),
                        ("隐藏", Some(DevSecondaryLauncher::Hidden)),
                    ];
                    presets.into_iter().fold(
                        view().flex_row().flex_wrap().gap(px(6.0)),
                        |row, (label, preset)| {
                            let selected = match &preset {
                                Some(target) => !is_custom && &cur == target,
                                None => is_custom,
                            };
                            row.child(dev_chip_btn(label, selected, false, p, move || {
                                if let Some(target) = preset.clone() {
                                    custom_mode.set(false);
                                    custom_error.set(None);
                                    ui.set_dev_secondary_launcher(target.clone());
                                    ui.show_toast(format!("已切换第二快捷入口：{}", target.label()));
                                } else {
                                    custom_mode.set(true);
                                }
                            }))
                        },
                    )
                }))
                .child(when(custom_mode, move || {
                    let submit_tpl = save_custom_when.clone();
                    view()
                        .flex_col()
                        .gap(px(8.0))
                        .p(px(12.0))
                        .rounded(px(if is_win11(skin) { 6.0 } else { 10.0 }))
                        .bg(p.bg_subtle)
                        .border_1()
                        .border_color(p.border)
                        .child(
                            text("按钮名称")
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_2),
                        )
                        .child(dev_drawer_input(
                            "按钮名称",
                            "例如 Neovim、Warp",
                            custom_label,
                            false,
                            None,
                            skin,
                            p,
                        ))
                        .child(
                            text("启动命令模板（支持 {peer} 与 {port} 占位符，直接执行防注入）")
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_2),
                        )
                        .child(dev_drawer_input(
                            "启动命令模板",
                            "ssh -p {port} 127.0.0.1",
                            custom_template,
                            false,
                            Some(submit_tpl),
                            skin,
                            p,
                        ))
                        .child(dynamic(move || {
                            custom_error.get().map(|err| inline_note(err, Tone::Red, p))
                        }))
                })),
        )
        .into_element();

    let save_footer = save_custom.clone();
    let footer = view()
        .flex_row()
        .items_center()
        .justify_end()
        .gap(px(8.0))
        .child(action_button(
            "取消",
            ButtonVariant::Secondary,
            true,
            move || open.set(false),
            p,
        ))
        .child(action_button(
            "完成",
            ButtonVariant::Primary,
            true,
            move || {
                if custom_mode.get_untracked() {
                    save_footer();
                } else {
                    open.set(false);
                }
            },
            p,
        ))
        .into_element();

    skin_modal_shell(
        skin,
        "默认启动器与快捷入口",
        448.0,
        body,
        footer,
        move || open.set(false),
        p,
    )
}

// ============================================================================
// Shared Desktop Drawer System (Win11 344px SplitView + AppleDesktop Sheet)
// ============================================================================

struct DrawerHeaderMeta {
    title: String,
    subtitle: Option<String>,
    diag_peer_id: Option<(String, bool, bool)>, // (peer_id, online, is_relay)
}

fn drawer_header_meta(ui: Ui, drawer: &DevDrawer) -> DrawerHeaderMeta {
    match drawer {
        DevDrawer::Peer(peer_id) => ui.state.with_untracked(|s| {
            let dev = s.devices.iter().find(|d| d.id == *peer_id);
            let name = dev
                .map(peer_display_name)
                .unwrap_or_else(|| crate::short_id(peer_id).to_owned());
            let (route_label, online, is_relay) = dev
                .map(|d| {
                    let (raw, connected, _) = crate::devices_v3::device_connection(s, d);
                    let ok = connected || raw == "链路状态未报告";
                    let (lbl, relay) = compact_route_label(&raw);
                    (if ok { lbl } else { "当前离线".to_owned() }, ok, relay)
                })
                .unwrap_or(("当前离线".to_owned(), false, false));
            let role = dev
                .map(|d| if d.administrator { "管理员" } else { "成员" })
                .unwrap_or("成员");
            DrawerHeaderMeta {
                title: name,
                subtitle: Some(format!("{route_label} · {role}")),
                diag_peer_id: Some((peer_id.clone(), online, is_relay)),
            }
        }),
        DevDrawer::NewSession(_) => DrawerHeaderMeta {
            title: "新建会话".to_owned(),
            subtitle: Some("远端保留 tmux 会话 · 单台上限 16 个".to_owned()),
            diag_peer_id: None,
        },
        DevDrawer::EditForward(opt) => DrawerHeaderMeta {
            title: if opt.is_some() {
                "编辑端口映射".to_owned()
            } else {
                "新建端口映射".to_owned()
            },
            subtitle: Some("仅绑定本机 127.0.0.1 · 最多 8 条活跃".to_owned()),
            diag_peer_id: None,
        },
        DevDrawer::EditBookmark(opt) => DrawerHeaderMeta {
            title: if opt.is_some() {
                "编辑内网服务".to_owned()
            } else {
                "添加快速内网服务".to_owned()
            },
            subtitle: Some("经跳板本机临时回环打开 · 零占固定端口".to_owned()),
            diag_peer_id: None,
        },
        DevDrawer::LocalTerminal => DrawerHeaderMeta {
            title: "本机远程终端".to_owned(),
            subtitle: Some("直连用户默认 tmux / WSL 会话环境".to_owned()),
            diag_peer_id: None,
        },
        DevDrawer::LocalPorts => DrawerHeaderMeta {
            title: "本机开放端口".to_owned(),
            subtitle: Some("TCP/UDP 端口白名单与内网网页源站独立管理".to_owned()),
            diag_peer_id: None,
        },
        DevDrawer::LocalGuests => DrawerHeaderMeta {
            title: "访客链接".to_owned(),
            subtitle: Some("单节点 · 单服务 · 固定截止期".to_owned()),
            diag_peer_id: None,
        },
        DevDrawer::AllPeers => DrawerHeaderMeta {
            title: "全部在线开发设备".to_owned(),
            subtitle: None,
            diag_peer_id: None,
        },
        DevDrawer::AllSessions => DrawerHeaderMeta {
            title: "全部会话".to_owned(),
            subtitle: None,
            diag_peer_id: None,
        },
        DevDrawer::AllForwards => DrawerHeaderMeta {
            title: "全部端口映射".to_owned(),
            subtitle: None,
            diag_peer_id: None,
        },
    }
}

pub(crate) fn render_win11_drawer(ui: Ui) -> Option<AnyElement> {
    let drawer = ui.dev_drawer.get()?;
    let p = ui.palette();
    let meta = drawer_header_meta(ui, &drawer);
    let body = render_drawer_body(ui, drawer, PlatformSkin::FluentWin11, p);

    let mut header_meta_col = view().flex_col().flex_1().min_w(px(0.0)).gap(px(4.0)).child(
        text(meta.title)
            .text_size(px(16.0))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(p.text_1)
            .truncate(),
    );

    if let Some((pid, online, is_relay)) = meta.diag_peer_id {
        let sub_text = meta.subtitle.unwrap_or_default();
        let dot_color = if !online {
            p.dot_offline
        } else if is_relay {
            p.amber
        } else {
            p.green
        };
        header_meta_col = header_meta_col.child(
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
                        .child(
                            view()
                                .size(px(7.0))
                                .flex_shrink_0()
                                .rounded_full()
                                .bg(dot_color),
                        )
                        .child(
                            tabular_text(sub_text)
                                .text_size(px(11.5))
                                .text_color(p.text_2)
                                .truncate(),
                        ),
                )
                .child(dev_hd_action_btn(
                    "连接体检",
                    !online,
                    PlatformSkin::FluentWin11,
                    p,
                    move || ui.open_diag(Some(pid.clone())),
                )),
        );
    } else if let Some(sub) = meta.subtitle {
        header_meta_col = header_meta_col.child(
            text(sub)
                .text_size(px(11.5))
                .text_color(p.text_2)
                .truncate(),
        );
    }

    Some(
        view()
            .flex_col()
            .flex_shrink_0()
            .w(px(344.0))
            .max_w(relative(1.0))
            .min_h(px(0.0))
            .bg(theme_v4::fluent_inspector_pane_bg(p))
            .border_l_1()
            .border_color(p.border)
            .overflow_hidden()
            .child(
                view()
                    .flex_row()
                    .flex_shrink_0()
                    .items_start()
                    .justify_between()
                    .gap(px(8.0))
                    .px(px(16.0))
                    .pt(px(14.0))
                    .pb(px(12.0))
                    .border_b_1()
                    .border_b_color(theme_v4::fluent_divider_color(p))
                    .child(header_meta_col)
                    .child(dev_compact_icon_btn(
                        UiIcon::Close,
                        12.0,
                        28.0,
                        "关闭抽屉",
                        false,
                        PlatformSkin::FluentWin11,
                        p,
                        move || ui.dev_drawer.set(None),
                    )),
            )
            .child(
                scroll()
                    .flex_1()
                    .min_h(px(0.0))
                    .child(
                        view()
                            .flex_col()
                            .gap(px(12.0))
                            .px(px(16.0))
                            .py(px(14.0))
                            .child(body),
                    ),
            )
            .into_element(),
    )
}

fn render_apple_drawer_sheet(ui: Ui, drawer: DevDrawer, p: UiPalette) -> AnyElement {
    let meta = drawer_header_meta(ui, &drawer);
    let body = render_drawer_body(ui, drawer, PlatformSkin::AppleDesktop, p);
    let mut sheet = apple_sheet(
        meta.title,
        500.0,
        None,
        move || ui.dev_drawer.set(None),
        p,
    );
    if let Some((pid, online, is_relay)) = meta.diag_peer_id {
        let sub_text = meta.subtitle.unwrap_or_default();
        let dot_color = if !online {
            p.dot_offline
        } else if is_relay {
            p.amber
        } else {
            p.green
        };
        sheet = sheet.child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .px(px(12.0))
                .py(px(9.0))
                .rounded(px(12.0))
                .bg(p.bg_card)
                .border_1()
                .border_color(p.border)
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .child(view().size(px(8.0)).rounded_full().bg(dot_color))
                        .child(
                            tabular_text(sub_text)
                                .text_size(px(12.5))
                                .text_color(p.text_2)
                                .truncate(),
                        ),
                )
                .child(dev_hd_action_btn(
                    "连接体检",
                    !online,
                    PlatformSkin::AppleDesktop,
                    p,
                    move || ui.open_diag(Some(pid.clone())),
                )),
        );
    } else if let Some(sub) = meta.subtitle {
        sheet = sheet.child(text(sub).text_size(px(12.0)).text_color(p.text_2));
    }
    sheet.child(body).into_element()
}

fn drawer_section_label(label: impl Into<String>, p: UiPalette) -> Text {
    text(label.into())
        .text_size(px(11.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(p.text_2)
}

fn drawer_card(skin: PlatformSkin, p: UiPalette) -> View {
    dev_card_surface(skin, p)
        .flex_col()
        .gap(px(10.0))
        .p(px(12.0))
}

fn render_drawer_body(ui: Ui, drawer: DevDrawer, skin: PlatformSkin, p: UiPalette) -> AnyElement {
    match drawer {
        DevDrawer::Peer(peer_id) => render_peer_drawer(ui, peer_id, skin, p),
        DevDrawer::NewSession(preselect) => render_new_session_drawer(ui, preselect, skin, p),
        DevDrawer::EditForward(edit_id) => render_edit_forward_drawer(ui, edit_id, skin, p),
        DevDrawer::EditBookmark(edit_id) => render_edit_bookmark_drawer(ui, edit_id, skin, p),
        DevDrawer::LocalTerminal => render_local_terminal_drawer(ui, skin, p),
        DevDrawer::LocalPorts => render_local_ports_drawer(ui, skin, p),
        DevDrawer::LocalGuests => render_local_guests_drawer(ui, skin, p),
        DevDrawer::AllPeers => render_all_peers_drawer(ui, skin, p),
        DevDrawer::AllSessions => render_all_sessions_drawer(ui, skin, p),
        DevDrawer::AllForwards => render_all_forwards_drawer(ui, skin, p),
    }
}

fn render_peer_drawer(ui: Ui, peer_id: String, skin: PlatformSkin, p: UiPalette) -> AnyElement {
    let acl_subpage = signal(false);
    let inline_launcher_edit = signal(false);
    let ws_draft = signal(String::new());
    let ws_err = signal(Option::<String>::None);
    let confirm_kill = signal(Option::<String>::None);

    let pid_caps = peer_id.clone();
    let peer_caps_memo = computed(move || {
        ui.state.with(|s| {
            let dev = s.devices.iter().find(|d| d.id == pid_caps)?;
            let name = peer_display_name(dev);
            let (raw_route, connected, _) = crate::devices_v3::device_connection(s, dev);
            let online = connected || raw_route == "链路状态未报告";
            let caps = peer_dev_caps(s, dev);
            Some((name, online, caps.term, caps.tcp))
        })
    });

    let pid_ws = peer_id.clone();
    let workspaces_memo = computed(move || {
        ui.state.with(|s| {
            s.terminal_workspaces
                .get(&pid_ws)
                .map(|w| w.workspaces.clone())
                .unwrap_or_default()
        })
    });

    let pid_acl = peer_id.clone();
    let acl_states_memo = computed(move || {
        ui.state.with(|s| {
            let dev = s.devices.iter().find(|d| d.id == pid_acl)?;
            let name = peer_display_name(dev);
            let nid = pid_acl.parse::<NodeId>().ok();
            let acl_states: Vec<(AclService, &'static str, bool)> = DEV_ACL_SERVICES
                .iter()
                .map(|&(svc, lbl)| {
                    let allowed = nid
                        .map(|id| local_peer_acl_allowed(s, svc, &id))
                        .unwrap_or(true);
                    (svc, lbl, allowed)
                })
                .collect();
            Some((name, nid, acl_states))
        })
    });

    let peer_missing_memo = computed(move || peer_caps_memo.with(Option::is_none));
    let show_acl_memo = computed(move || acl_subpage.get() && peer_caps_memo.with(Option::is_some));
    let show_main_memo =
        computed(move || !acl_subpage.get() && peer_caps_memo.with(Option::is_some));
    let show_sessions_memo = computed(move || {
        peer_caps_memo.with(|c| matches!(c, Some((_, true, true, _))))
    });
    let show_secondary_memo = computed(move || {
        peer_caps_memo.with(|c| matches!(c, Some((_, true, _, true))))
    });

    let pid_create = peer_id.clone();
    let create_session: Rc<dyn Fn()> = Rc::new(move || {
        let existing_ws = ui.state.with_untracked(|s| {
            s.terminal_workspaces
                .get(&pid_create)
                .map(|w| w.workspaces.clone())
                .unwrap_or_default()
        });
        if existing_ws.len() >= MAX_WORKSPACES_PER_PEER {
            ws_err.set(Some("已达单机 16 个会话上限。".into()));
            return;
        }
        let raw = ws_draft.get_untracked();
        let trimmed = raw.trim();
        let chosen = if trimmed.is_empty() {
            None
        } else {
            if let Err(err) = validate_workspace_name(trimmed) {
                ws_err.set(Some(err.to_owned()));
                return;
            }
            if existing_ws.iter().any(|w| w == trimmed) {
                ws_err.set(Some(format!("会话「{trimmed}」已存在。")));
                return;
            }
            Some(trimmed.to_owned())
        };
        ws_err.set(None);
        ws_draft.set(String::new());
        ui.send(Action::CreateTerminalWorkspace {
            peer: pid_create.clone(),
            workspace: chosen.clone(),
        });
        if let Some(ws_name) = chosen {
            ui.show_toast(format!("已请求新建会话「{ws_name}」"));
        } else {
            ui.show_toast("已请求新建远端 tmux 会话".into());
        }
    });

    let missing_view = when(
        move || peer_missing_memo.get(),
        move || inline_note("该设备当前不在成员列表中。", Tone::Neutral, p),
    );

    let acl_subpage_view = when(
        move || show_acl_memo.get(),
        move || {
            dynamic(move || {
                let Some((name, nid, acl_states)) = acl_states_memo.get() else {
                    return view().into_element();
                };
                let any_allowed = acl_states.iter().any(|(_, _, on)| *on);
                let mut col = view()
                    .flex_col()
                    .gap(px(10.0))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(dev_hd_action_btn("← 返回", false, skin, p, move || {
                                acl_subpage.set(false)
                            }))
                            .child(dev_hd_action_btn(
                                if any_allowed {
                                    "全部禁止"
                                } else {
                                    "恢复全部允许"
                                },
                                nid.is_none(),
                                skin,
                                p,
                                move || {
                                    if let Some(node_id) = nid {
                                        let target = !any_allowed;
                                        for &(svc, _) in &DEV_ACL_SERVICES {
                                            ui.send(Action::SetLocalServicePeerRule {
                                                service: svc,
                                                peer: node_id,
                                                allowed: target,
                                            });
                                        }
                                        ui.show_toast(if target {
                                            format!("已恢复允许 {name} 访问本机开发能力")
                                        } else {
                                            format!("已禁止 {name} 访问本机全部开发能力")
                                        });
                                    }
                                },
                            )),
                    );

                let mut card = dev_card_surface(skin, p).flex_col().overflow_hidden();
                for (idx, (svc, label, allowed)) in acl_states.into_iter().enumerate() {
                    card = card.child(
                        view()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(10.0))
                            .px(px(12.0))
                            .py(px(10.0))
                            .when(idx > 0, |v| v.border_t_1().border_t_color(p.border))
                            .child(
                                view()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .child(
                                        text(label)
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text_1),
                                    )
                                    .child(
                                        text(if allowed { "允许访问" } else { "已禁止" })
                                            .text_size(px(11.0))
                                            .text_color(p.text_3),
                                    ),
                            )
                            .child(dev_switch(
                                label,
                                move || allowed,
                                nid.is_none(),
                                skin,
                                p,
                                move |next| {
                                    if let Some(node_id) = nid {
                                        ui.send(Action::SetLocalServicePeerRule {
                                            service: svc,
                                            peer: node_id,
                                            allowed: next,
                                        });
                                    }
                                },
                            )),
                    );
                }
                col = col.child(card);
                col.into_element()
            })
        },
    );

    let pid_list = peer_id.clone();
    let pid_sec = peer_id.clone();
    let create_for_main = create_session.clone();
    let main_view = when(
        move || show_main_memo.get(),
        move || {
            let pid_list_s = pid_list.clone();
            let create_for_sessions = create_for_main.clone();
            let sessions_section = when(
                move || show_sessions_memo.get(),
                move || {
                    let create_enter = create_for_sessions.clone();
                    let create_btn = create_for_sessions.clone();
                    let pid_ws_list = pid_list_s.clone();

                    view()
                        .flex_col()
                        .gap(px(10.0))
                        .child(dynamic(move || {
                            let ws_count = workspaces_memo.with(Vec::len);
                            let at_cap = ws_count >= MAX_WORKSPACES_PER_PEER;
                            drawer_section_label(
                                format!(
                                    "会话 ({ws_count}/{MAX_WORKSPACES_PER_PEER}){}",
                                    if at_cap { " · 已满" } else { "" }
                                ),
                                p,
                            )
                        }))
                        .child(
                            drawer_card(skin, p)
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.0))
                                        .child(
                                            dev_drawer_input(
                                                "新会话名",
                                                "新会话名（留空自动命名）",
                                                ws_draft,
                                                false,
                                                Some(create_enter),
                                                skin,
                                                p,
                                            )
                                            .flex_1()
                                            .min_w(px(0.0)),
                                        )
                                        .child(dynamic(move || {
                                            let at_cap = workspaces_memo
                                                .with(|w| w.len() >= MAX_WORKSPACES_PER_PEER);
                                            let create_btn_c = create_btn.clone();
                                            action_button_sm(
                                                "新建",
                                                ButtonVariant::Primary,
                                                p,
                                                move || create_btn_c(),
                                            )
                                            .disabled(at_cap)
                                        })),
                                )
                                .child(dynamic(move || {
                                    ws_err.get().map(|err| inline_note(err, Tone::Red, p))
                                })),
                        )
                        .child(dynamic(move || {
                            let workspaces = workspaces_memo.get();
                            if workspaces.is_empty() {
                                return None;
                            }
                            let name = peer_caps_memo
                                .with(|c| c.as_ref().map(|(n, _, _, _)| n.clone()))
                                .unwrap_or_default();
                            let mut list_card =
                                dev_card_surface(skin, p).flex_col().overflow_hidden();
                            let current_cf = confirm_kill.get();
                            for (idx, ws) in workspaces.iter().enumerate() {
                                let is_cf = current_cf.as_deref() == Some(ws.as_str());
                                if is_cf {
                                    let pid_kill = pid_ws_list.clone();
                                    let ws_kill = ws.clone();
                                    list_card = list_card.child(
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .gap(px(6.0))
                                            .px(px(12.0))
                                            .py(px(9.0))
                                            .bg(p.red_soft)
                                            .when(idx > 0, |v| {
                                                v.border_t_1().border_t_color(p.red_border)
                                            })
                                            .child(
                                                view()
                                                    .flex_col()
                                                    .flex_1()
                                                    .min_w(px(0.0))
                                                    .child(
                                                        text(format!("结束「{ws}」？"))
                                                            .text_size(px(12.0))
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .text_color(p.red_ink),
                                                    )
                                                    .child(
                                                        text("将销毁远端 tmux 会话")
                                                            .text_size(px(11.0))
                                                            .text_color(p.red_ink),
                                                    ),
                                            )
                                            .child(
                                                view()
                                                    .flex_row()
                                                    .flex_shrink_0()
                                                    .gap(px(4.0))
                                                    .child(action_button_xs(
                                                        "取消",
                                                        ButtonVariant::Secondary,
                                                        p,
                                                        move || confirm_kill.set(None),
                                                    ))
                                                    .child(action_button_xs(
                                                        "确认结束",
                                                        ButtonVariant::Danger,
                                                        p,
                                                        move || {
                                                            ui.send(Action::EndTerminalWorkspace {
                                                                peer: pid_kill.clone(),
                                                                workspace: ws_kill.clone(),
                                                            });
                                                            ui.show_toast(format!(
                                                                "已请求结束会话「{ws_kill}」"
                                                            ));
                                                            confirm_kill.set(None);
                                                        },
                                                    )),
                                            ),
                                    );
                                } else {
                                    let attach_name = name.clone();
                                    let attach_ws = ws.clone();
                                    let copy_name = name.clone();
                                    let copy_ws = ws.clone();
                                    let ask_ws = ws.clone();
                                    list_card = list_card.child(
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .gap(px(8.0))
                                            .px(px(12.0))
                                            .py(px(9.0))
                                            .when(idx > 0, |v| {
                                                v.border_t_1().border_t_color(p.border)
                                            })
                                            .hover(move |s| s.bg(p.bg_subtle))
                                            .child(
                                                button()
                                                    .accessibility_label(Some(SharedString::from(
                                                        format!("接回会话 {ws}"),
                                                    )))
                                                    .flex_col()
                                                    .flex_1()
                                                    .min_w(px(0.0))
                                                    .items_start()
                                                    .bg(Color::TRANSPARENT)
                                                    .on_press(move || {
                                                        launch_terminal_action(
                                                            ui,
                                                            &attach_name,
                                                            Some(&attach_ws),
                                                        )
                                                    })
                                                    .child(
                                                        tabular_text(ws.clone())
                                                            .text_size(px(12.5))
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .text_color(p.text_1)
                                                            .truncate(),
                                                    )
                                                    .child(
                                                        text("后台保留 · 点击接回")
                                                            .text_size(px(11.0))
                                                            .text_color(p.text_3),
                                                    ),
                                            )
                                            .child(
                                                view()
                                                    .flex_row()
                                                    .flex_shrink_0()
                                                    .gap(px(4.0))
                                                    .child(action_button_xs(
                                                        "复制",
                                                        ButtonVariant::Secondary,
                                                        p,
                                                        move || {
                                                            let cmd =
                                                                terminal_launch::ssh_command_string(
                                                                    &copy_name,
                                                                    Some(&copy_ws),
                                                                );
                                                            let _ = set_clipboard_text(cmd.clone());
                                                            ui.show_toast(format!("已复制：{cmd}"));
                                                        },
                                                    ))
                                                    .child(action_button_xs(
                                                        "结束",
                                                        ButtonVariant::Danger,
                                                        p,
                                                        move || {
                                                            confirm_kill.set(Some(ask_ws.clone()))
                                                        },
                                                    )),
                                            ),
                                    );
                                }
                            }
                            Some(list_card)
                        }))
                },
            );

            let pid_sec_c = pid_sec.clone();
            let secondary_section = when(
                move || show_secondary_memo.get(),
                move || {
                    let pid_s = pid_sec_c.clone();
                    dynamic(move || {
                        let name = peer_caps_memo
                            .with(|c| c.as_ref().map(|(n, _, _, _)| n.clone()))
                            .unwrap_or_default();
                        let launcher = ui.dev_secondary_launcher.get();
                        let tool_btn_label = if launcher.is_hidden() {
                            "用 VS Code 打开".to_owned()
                        } else {
                            format!("用 {} 打开", launcher.label())
                        };
                        let pid_tool = pid_s.clone();
                        let name_tool = name.clone();
                        let pid_ssh = pid_s.clone();
                        let name_ssh = name.clone();

                        view()
                            .flex_col()
                            .gap(px(10.0))
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .child(drawer_section_label("快捷启动入口与外部 SSH", p))
                                    .child(dev_hd_action_btn(
                                        if inline_launcher_edit.get() {
                                            "收起"
                                        } else {
                                            "更换入口"
                                        },
                                        false,
                                        skin,
                                        p,
                                        move || inline_launcher_edit.update(|v| *v = !*v),
                                    )),
                            )
                            .child(
                                drawer_card(skin, p)
                                    .child(
                                        view()
                                            .flex_row()
                                            .gap(px(8.0))
                                            .child(
                                                action_button_sm(
                                                    tool_btn_label,
                                                    ButtonVariant::Secondary,
                                                    p,
                                                    move || {
                                                        if ui
                                                            .dev_secondary_launcher
                                                            .get_untracked()
                                                            .is_hidden()
                                                        {
                                                            let (port, mesh_ip) =
                                                                ui.state.with_untracked(|s| {
                                                                    let fwds = s
                                                                        .host_features
                                                                        .as_ref()
                                                                        .and_then(|f| {
                                                                            f.forward_rules
                                                                                .as_deref()
                                                                        })
                                                                        .unwrap_or(&[]);
                                                                    (
                                                                        find_active_ssh_forward_port(
                                                                            fwds, &pid_tool,
                                                                        ),
                                                                        peer_mesh_ipv4(
                                                                            s, &pid_tool,
                                                                        ),
                                                                    )
                                                                });
                                                            let target_host = if port.is_some() {
                                                                name_tool.as_str()
                                                            } else {
                                                                mesh_ip
                                                                    .as_deref()
                                                                    .unwrap_or(&name_tool)
                                                            };
                                                            match terminal_launch::launch_secondary_tool(
                                                                &DevSecondaryLauncher::VsCode,
                                                                target_host,
                                                                port,
                                                            ) {
                                                                LaunchOutcome::Launched(c)
                                                                | LaunchOutcome::Copied(c) => {
                                                                    ui.show_toast(format!(
                                                                        "VS Code：{c}"
                                                                    ))
                                                                }
                                                                LaunchOutcome::Failed(e) => {
                                                                    ui.show_toast(e)
                                                                }
                                                            }
                                                        } else {
                                                            launch_secondary_action(
                                                                ui, &pid_tool, &name_tool,
                                                            );
                                                        }
                                                    },
                                                )
                                                .flex_1(),
                                            )
                                            .child(
                                                action_button_sm(
                                                    "复制 SSH 命令",
                                                    ButtonVariant::Secondary,
                                                    p,
                                                    move || {
                                                        copy_ssh_tunnel_command(
                                                            ui, &pid_ssh, &name_ssh,
                                                        )
                                                    },
                                                )
                                                .flex_1(),
                                            ),
                                    )
                                    .child(when(inline_launcher_edit, move || {
                                        dynamic(move || {
                                            let cur = ui.dev_secondary_launcher.get();
                                            let presets: [(&str, DevSecondaryLauncher); 5] = [
                                                ("VS Code", DevSecondaryLauncher::VsCode),
                                                ("Cursor", DevSecondaryLauncher::Cursor),
                                                ("Zed", DevSecondaryLauncher::Zed),
                                                ("Windsurf", DevSecondaryLauncher::Windsurf),
                                                ("隐藏", DevSecondaryLauncher::Hidden),
                                            ];
                                            presets.into_iter().fold(
                                                view().flex_row().flex_wrap().gap(px(5.0)),
                                                |row, (lbl, preset)| {
                                                    let sel = cur == preset;
                                                    row.child(dev_chip_btn(
                                                        lbl,
                                                        sel,
                                                        false,
                                                        p,
                                                        move || {
                                                            ui.set_dev_secondary_launcher(
                                                                preset.clone(),
                                                            );
                                                            ui.show_toast(format!(
                                                                "已切换第二快捷入口：{}",
                                                                preset.label()
                                                            ));
                                                        },
                                                    ))
                                                },
                                            )
                                        })
                                    }))
                                    .child(
                                        text("自动复用或建立本机 → 对端 :22 TCP 映射（计入全局 8/8 配额）。")
                                            .text_size(px(11.0))
                                            .text_color(p.text_3),
                                    ),
                            )
                    })
                },
            );

            let acl_entry_section = dynamic(move || {
                let Some((name, _nid, acl_states)) = acl_states_memo.get() else {
                    return view().into_element();
                };
                let allowed_cnt = acl_states.iter().filter(|(_, _, on)| *on).count();
                let acl_summary = if allowed_cnt == DEV_ACL_SERVICES.len() {
                    "全部允许".to_owned()
                } else if allowed_cnt == 0 {
                    "已全部禁止".to_owned()
                } else {
                    format!("已允许 {allowed_cnt}/{}", DEV_ACL_SERVICES.len())
                };

                view()
                    .flex_col()
                    .gap(px(10.0))
                    .child(drawer_section_label("本机入站权限（减法控制）", p))
                    .child(
                        dev_card_surface(skin, p).overflow_hidden().child(
                            button()
                                .accessibility_label(Some(SharedString::from(format!(
                                    "管理 {name} 访问本机开发权限"
                                ))))
                                .w_full()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(8.0))
                                .px(px(12.0))
                                .py(px(10.0))
                                .bg(Color::TRANSPARENT)
                                .hover(move |s| s.bg(p.bg_subtle))
                                .on_press(move || acl_subpage.set(true))
                                .child(
                                    view()
                                        .flex_col()
                                        .items_start()
                                        .gap(px(2.0))
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .child(
                                            text(format!("允许「{name}」访问本机"))
                                                .text_size(px(12.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(p.text_1),
                                        )
                                        .child(
                                            text("终端、TCP/UDP 转发与内网网页")
                                                .text_size(px(11.0))
                                                .text_color(p.text_3),
                                        ),
                                )
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(4.0))
                                        .child(
                                            text(acl_summary)
                                                .text_size(px(11.5))
                                                .text_color(p.text_2),
                                        )
                                        .child(dev_icon(
                                            UiIcon::ChevronRight,
                                            12.0,
                                            p.text_3,
                                            skin,
                                        )),
                                ),
                        ),
                    )
                    .into_element()
            });

            view()
                .flex_col()
                .gap(px(12.0))
                .child(sessions_section)
                .child(secondary_section)
                .child(acl_entry_section)
        },
    );

    view()
        .flex_col()
        .gap(px(10.0))
        .child(missing_view)
        .child(acl_subpage_view)
        .child(main_view)
        .into_element()
}

fn render_new_session_drawer(
    ui: Ui,
    preselect: Option<String>,
    skin: PlatformSkin,
    p: UiPalette,
) -> AnyElement {
    let initial_peer = ui.state.with_untracked(|s| {
        if let Some(pid) = preselect.as_deref()
            && s.devices.iter().any(|d| !d.own && d.id == pid)
        {
            return pid.to_owned();
        }
        s.devices
            .iter()
            .filter(|d| !d.own && remote_service_usable(s, d, AclService::Terminal))
            .find(|d| {
                let (raw, conn, _) = crate::devices_v3::device_connection(s, d);
                (conn || raw == "链路状态未报告")
                    && s.terminal_workspaces
                        .get(&d.id)
                        .map(|w| w.workspaces.len())
                        .unwrap_or(0)
                        < MAX_WORKSPACES_PER_PEER
            })
            .map(|d| d.id.clone())
            .unwrap_or_default()
    });

    let selected_peer = signal(initial_peer);
    let ws_draft = signal(String::new());
    let err_msg = signal(Option::<String>::None);

    let submit: Rc<dyn Fn()> = Rc::new(move || {
        let pid = selected_peer.get_untracked();
        if pid.is_empty() {
            err_msg.set(Some("请先选择一台支持远程终端的在线设备。".into()));
            return;
        }
        let existing = ui.state.with_untracked(|s| {
            s.terminal_workspaces
                .get(&pid)
                .map(|w| w.workspaces.clone())
                .unwrap_or_default()
        });
        if existing.len() >= MAX_WORKSPACES_PER_PEER {
            err_msg.set(Some("所选设备已达 16 个会话上限。".into()));
            return;
        }
        let raw = ws_draft.get_untracked();
        let trimmed = raw.trim();
        let ws_opt = if trimmed.is_empty() {
            None
        } else {
            if let Err(err) = validate_workspace_name(trimmed) {
                err_msg.set(Some(err.to_owned()));
                return;
            }
            if existing.iter().any(|w| w == trimmed) {
                err_msg.set(Some(format!("会话「{trimmed}」已存在。")));
                return;
            }
            Some(trimmed.to_owned())
        };
        ui.send(Action::CreateTerminalWorkspace {
            peer: pid,
            workspace: ws_opt,
        });
        ui.show_toast("正在创建并打开会话…".into());
        err_msg.set(None);
        ui.dev_drawer.set(None);
    });

    let submit_enter = submit.clone();
    let submit_btn = submit.clone();

    drawer_card(skin, p)
        .child(drawer_section_label("选择远端设备", p))
        .child(dynamic(move || {
            let cur = selected_peer.get();
            let peers = ui.state.with(|s| {
                s.devices
                    .iter()
                    .filter(|d| !d.own && remote_service_usable(s, d, AclService::Terminal))
                    .filter(|d| {
                        let (raw, conn, _) = crate::devices_v3::device_connection(s, d);
                        conn || raw == "链路状态未报告"
                    })
                    .map(|d| {
                        let cnt = s
                            .terminal_workspaces
                            .get(&d.id)
                            .map(|w| w.workspaces.len())
                            .unwrap_or(0);
                        (d.id.clone(), peer_display_name(d), cnt)
                    })
                    .collect::<Vec<_>>()
            });
            if peers.is_empty() {
                return text("当前无支持远程终端的在线设备。")
                    .text_size(px(12.0))
                    .text_color(p.text_3)
                    .into_element();
            }
            peers
                .into_iter()
                .fold(
                    view().flex_row().flex_wrap().gap(px(6.0)),
                    |row, (id, name, cnt)| {
                        let sel = cur == id;
                        let full = cnt >= MAX_WORKSPACES_PER_PEER;
                        let lbl = format!("{name} {cnt}/{MAX_WORKSPACES_PER_PEER}");
                        row.child(dev_chip_btn(lbl, sel, full, p, move || {
                            selected_peer.set(id.clone());
                            err_msg.set(None);
                        }))
                    },
                )
                .into_element()
        }))
        .child(drawer_section_label("会话名称（留空自动取 tmux 原生名）", p))
        .child(dev_drawer_input(
            "会话名称",
            "例如 api-prod、logs（留空自动命名）",
            ws_draft,
            true,
            Some(submit_enter),
            skin,
            p,
        ))
        .child(dynamic(move || {
            err_msg.get().map(|err| inline_note(err, Tone::Red, p))
        }))
        .child(
            text("断开终端窗口仅分离附着，远端进程继续运行；单台设备上限 16 个会话。")
                .text_size(px(11.0))
                .text_color(p.text_3),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_end()
                .gap(px(8.0))
                .child(action_button_sm(
                    "取消",
                    ButtonVariant::Secondary,
                    p,
                    move || ui.dev_drawer.set(None),
                ))
                .child(action_button_sm(
                    "新建并打开",
                    ButtonVariant::Primary,
                    p,
                    move || submit_btn(),
                )),
        )
        .into_element()
}

fn render_edit_forward_drawer(
    ui: Ui,
    edit_id: Option<String>,
    skin: PlatformSkin,
    p: UiPalette,
) -> AnyElement {
    let existing = edit_id.as_deref().and_then(|id| {
        ui.state.with_untracked(|s| {
            let active = s
                .host_features
                .as_ref()
                .and_then(|f| f.forward_rules.as_deref())
                .unwrap_or(&[]);
            if let Some(live) = active.iter().find(|r| r.id == id) {
                let proto = if live.protocol.eq_ignore_ascii_case("udp") {
                    ForwardProtocol::Udp
                } else {
                    ForwardProtocol::Tcp
                };
                return Some((
                    live.id.clone(),
                    live.peer.to_string(),
                    proto,
                    live.target.clone(),
                    short_target_port(&live.bind_addr),
                    true,
                ));
            }
            paused_forwards_snapshot(active)
                .into_iter()
                .find(|r| r.id == id)
                .map(|r| {
                    (
                        r.id,
                        r.peer.to_string(),
                        r.protocol,
                        r.target,
                        short_target_port(&r.bind_addr),
                        false,
                    )
                })
        })
    });

    let init_peer = existing
        .as_ref()
        .map(|(_, pid, _, _, _, _)| pid.clone())
        .unwrap_or_else(|| {
            ui.state.with_untracked(|s| {
                s.devices
                    .iter()
                    .find(|d| {
                        !d.own
                            && d.id.parse::<NodeId>().is_ok()
                            && (remote_service_usable(s, d, AclService::TcpForward)
                                || remote_service_usable(s, d, AclService::UdpForward))
                    })
                    .map(|d| d.id.clone())
                    .unwrap_or_default()
            })
        });
    let init_proto = existing
        .as_ref()
        .map(|(_, _, proto, _, _, _)| *proto)
        .unwrap_or(ForwardProtocol::Tcp);
    let init_remote = existing
        .as_ref()
        .map(|(_, _, _, target, _, _)| short_target_port(target))
        .unwrap_or_else(|| "5432".to_owned());
    let init_local = existing
        .as_ref()
        .map(|(_, _, _, _, lport, _)| lport.clone())
        .unwrap_or_default();
    let editing_info = existing.map(|(id, _, _, _, _, was_active)| (id, was_active));

    let selected_peer = signal(init_peer);
    let protocol = signal(init_proto);
    let remote_port = signal(init_remote);
    let local_port = signal(init_local);
    let err_msg = signal(Option::<String>::None);

    let editing_for_save = editing_info.clone();
    let submit: Rc<dyn Fn()> = Rc::new(move || {
        let peer_raw = selected_peer.get_untracked();
        let Ok(peer) = peer_raw.parse::<NodeId>() else {
            err_msg.set(Some("请先选择一台有效的目标设备。".into()));
            return;
        };
        let Some((target, rport)) = parse_remote_loopback_target(&remote_port.get_untracked())
        else {
            err_msg.set(Some("请输入有效的远端回环端口（如 5432 或 127.0.0.1:5432）。".into()));
            return;
        };
        let lport_raw = local_port.get_untracked();
        let lport = if lport_raw.trim().is_empty() {
            rport
        } else if let Some(parsed) = parse_port_strict(&lport_raw) {
            parsed
        } else {
            err_msg.set(Some("本机端口需为 1–65535 整数。".into()));
            return;
        };
        let proto = protocol.get_untracked();
        if let Some((old_id, was_active)) = &editing_for_save {
            let _ = remove_paused_forward(old_id);
            if *was_active {
                ui.send(Action::StopForward { id: old_id.clone() });
            }
        }
        let peer_name = ui.state.with_untracked(|s| ssh_target_for_peer(s, &peer_raw));
        ui.send(Action::StartForward {
            peer,
            bind_addr: format!("127.0.0.1:{lport}"),
            target,
            protocol: proto,
        });
        ui.show_toast(format!("已建立 127.0.0.1:{lport} → {peer_name}:{rport}"));
        err_msg.set(None);
        ui.dev_drawer.set(None);
    });

    let submit_r = submit.clone();
    let submit_l = submit.clone();
    let submit_btn = submit.clone();
    let is_edit = editing_info.is_some();

    drawer_card(skin, p)
        .child(drawer_section_label("远端设备", p))
        .child(dynamic(move || {
            let cur = selected_peer.get();
            let peers = ui.state.with(|s| {
                s.devices
                    .iter()
                    .filter(|d| !d.own && d.id.parse::<NodeId>().is_ok())
                    .map(|d| (d.id.clone(), peer_display_name(d)))
                    .collect::<Vec<_>>()
            });
            peers
                .into_iter()
                .fold(
                    view().flex_row().flex_wrap().gap(px(6.0)),
                    |row, (id, name)| {
                        let sel = cur == id;
                        row.child(dev_chip_btn(name, sel, false, p, move || {
                            selected_peer.set(id.clone());
                            err_msg.set(None);
                        }))
                    },
                )
                .into_element()
        }))
        .child(drawer_section_label("协议（TCP / UDP）", p))
        .child(dynamic(move || {
            let cur = protocol.get();
            apple_seg_bar(p)
                .child(apple_seg_item(
                    "TCP",
                    cur == ForwardProtocol::Tcp,
                    move || protocol.set(ForwardProtocol::Tcp),
                    p,
                ))
                .child(apple_seg_item(
                    "UDP",
                    cur == ForwardProtocol::Udp,
                    move || protocol.set(ForwardProtocol::Udp),
                    p,
                ))
        }))
        .child(
            view()
                .flex_row()
                .gap(px(8.0))
                .child(
                    view()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.0))
                        .gap(px(4.0))
                        .child(drawer_section_label("远端回环端口", p))
                        .child(dev_drawer_input(
                            "远端端口",
                            "如 5432",
                            remote_port,
                            true,
                            Some(submit_r),
                            skin,
                            p,
                        )),
                )
                .child(
                    view()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.0))
                        .gap(px(4.0))
                        .child(drawer_section_label("本机端口（留空同远端）", p))
                        .child(dev_drawer_input(
                            "本机端口",
                            "如 5432",
                            local_port,
                            false,
                            Some(submit_l),
                            skin,
                            p,
                        )),
                ),
        )
        .child(dynamic(move || {
            err_msg.get().map(|err| inline_note(err, Tone::Red, p))
        }))
        .child(
            text("仅绑定本机 127.0.0.1，全局最多 8 条活跃监听。")
                .text_size(px(11.0))
                .text_color(p.text_3),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(editing_info.map(|(del_id, was_active)| {
                    action_button_sm("移除", ButtonVariant::Danger, p, move || {
                        let _ = remove_paused_forward(&del_id);
                        if was_active {
                            ui.send(Action::StopForward { id: del_id.clone() });
                        }
                        ui.show_toast("已移除端口映射".into());
                        ui.dev_drawer.set(None);
                    })
                }))
                .child(view().flex_1())
                .child(action_button_sm(
                    "取消",
                    ButtonVariant::Secondary,
                    p,
                    move || ui.dev_drawer.set(None),
                ))
                .child(action_button_sm(
                    if is_edit { "保存" } else { "建立映射" },
                    ButtonVariant::Primary,
                    p,
                    move || submit_btn(),
                )),
        )
        .into_element()
}

fn render_edit_bookmark_drawer(
    ui: Ui,
    edit_id: Option<String>,
    skin: PlatformSkin,
    p: UiPalette,
) -> AnyElement {
    let existing = edit_id.as_deref().and_then(|id| {
        ui.dev_web_bookmarks
            .with_untracked(|list| list.iter().find(|b| b.id == id).cloned())
    });

    let init_peer = existing
        .as_ref()
        .map(|b| b.peer.clone())
        .unwrap_or_else(|| {
            ui.state.with_untracked(|s| {
                s.devices
                    .iter()
                    .find(|d| !d.own && remote_service_usable(s, d, AclService::Web))
                    .or_else(|| s.devices.iter().find(|d| !d.own))
                    .map(|d| d.id.clone())
                    .unwrap_or_default()
            })
        });
    let init_url = existing.as_ref().map(|b| b.url.clone()).unwrap_or_default();
    let init_title = existing
        .as_ref()
        .map(|b| b.title.clone())
        .unwrap_or_default();
    let editing_id = existing.map(|b| b.id);

    let selected_peer = signal(init_peer);
    let url_draft = signal(init_url);
    let title_draft = signal(init_title);
    let err_msg = signal(Option::<String>::None);

    let edit_id_save = editing_id.clone();
    let submit: Rc<dyn Fn()> = Rc::new(move || {
        let peer = selected_peer.get_untracked();
        if peer.is_empty() {
            err_msg.set(Some("请先选择跳板节点。".into()));
            return;
        }
        let Some(url) = normalize_web_url(&url_draft.get_untracked()) else {
            err_msg.set(Some("请输入有效端口（如 :3000）或 HTTP(S) 内网地址。".into()));
            return;
        };
        let raw_title = title_draft.get_untracked().trim().to_owned();
        let title = if raw_title.is_empty() {
            short_web_display(&url)
        } else {
            raw_title
        };
        let mut next = ui.dev_web_bookmarks.get_untracked();
        if let Some(id) = &edit_id_save {
            if let Some(item) = next.iter_mut().find(|b| b.id == *id) {
                item.peer = peer;
                item.title = title.clone();
                item.url = url;
            }
            ui.save_dev_web_bookmarks(next);
            ui.show_toast(format!("已更新服务书签「{title}」"));
        } else {
            let new_id = format!("bm_{}_{}", now_ms(), next.len() + 1);
            next.insert(
                0,
                DevWebBookmark {
                    id: new_id,
                    peer,
                    title: title.clone(),
                    url,
                },
            );
            ui.save_dev_web_bookmarks(next);
            ui.show_toast(format!("已添加内网服务「{title}」"));
        }
        err_msg.set(None);
        ui.dev_drawer.set(None);
    });

    let submit_url = submit.clone();
    let submit_title = submit.clone();
    let submit_btn = submit.clone();
    let is_edit = editing_id.is_some();

    drawer_card(skin, p)
        .child(drawer_section_label("跳板节点", p))
        .child(dynamic(move || {
            let cur = selected_peer.get();
            let peers = ui.state.with(|s| {
                s.devices
                    .iter()
                    .filter(|d| !d.own)
                    .map(|d| (d.id.clone(), peer_display_name(d)))
                    .collect::<Vec<_>>()
            });
            peers
                .into_iter()
                .fold(
                    view().flex_row().flex_wrap().gap(px(6.0)),
                    |row, (id, name)| {
                        let sel = cur == id;
                        row.child(dev_chip_btn(name, sel, false, p, move || {
                            selected_peer.set(id.clone());
                            err_msg.set(None);
                        }))
                    },
                )
                .into_element()
        }))
        .child(drawer_section_label("端口或内网地址（HTTP / HTTPS）", p))
        .child(dev_drawer_input(
            "内网地址",
            ":3000 或 http://192.168.1.1",
            url_draft,
            true,
            Some(submit_url),
            skin,
            p,
        ))
        .child(drawer_section_label("服务名称（选填）", p))
        .child(dev_drawer_input(
            "服务名称",
            "例如 Grafana、机房路由器",
            title_draft,
            false,
            Some(submit_title),
            skin,
            p,
        ))
        .child(dynamic(move || {
            err_msg.get().map(|err| inline_note(err, Tone::Red, p))
        }))
        .child(
            text("仅存为本机快捷入口，不修改远端配置；点击通过临时回环代理在原生浏览器打开。")
                .text_size(px(11.0))
                .text_color(p.text_3),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(editing_id.map(|del_id| {
                    action_button_sm("移除", ButtonVariant::Danger, p, move || {
                        let mut next = ui.dev_web_bookmarks.get_untracked();
                        next.retain(|b| b.id != del_id);
                        ui.save_dev_web_bookmarks(next);
                        ui.show_toast("已移除内网服务书签".into());
                        ui.dev_drawer.set(None);
                    })
                }))
                .child(view().flex_1())
                .child(action_button_sm(
                    "取消",
                    ButtonVariant::Secondary,
                    p,
                    move || ui.dev_drawer.set(None),
                ))
                .child(action_button_sm(
                    if is_edit { "保存" } else { "添加服务" },
                    ButtonVariant::Primary,
                    p,
                    move || submit_btn(),
                )),
        )
        .into_element()
}

fn render_local_terminal_drawer(ui: Ui, skin: PlatformSkin, p: UiPalette) -> AnyElement {
    let env_requested = signal(false);
    effect(move || {
        if !env_requested.get_untracked() {
            env_requested.set(true);
            ui.send(Action::LoadTerminalEnvironments);
        }
    });

    dynamic(move || {
        let (enabled, cfg, env, peers) = ui.state.with(|s| {
            let on = local_terminal_enabled(s);
            let cfg = local_terminal_provider(s).unwrap_or_default();
            let env = s.terminal_environments.clone();
            let list = s
                .devices
                .iter()
                .filter(|d| !d.own)
                .filter_map(|d| {
                    let nid = d.id.parse::<NodeId>().ok()?;
                    let (raw, conn, _) = crate::devices_v3::device_connection(s, d);
                    let online = conn || raw == "链路状态未报告";
                    let allowed = local_peer_acl_allowed(s, AclService::Terminal, &nid);
                    Some((nid, peer_display_name(d), online, allowed))
                })
                .collect::<Vec<_>>();
            (on, cfg, env, list)
        });

        let mut col = view().flex_col().gap(px(10.0));

        if let Some(ref e) = env {
            if !e.tmux_available {
                let warn_msg = if e.platform.eq_ignore_ascii_case("windows") {
                    if !e.active_user_session {
                        "当前无已登录 Windows 用户会话，服务模式暂无法访问用户 WSL。".to_owned()
                    } else if e.distributions.is_empty() {
                        "未检测到可用的 WSL 发行版，请先安装 WSL 并在其中安装 tmux。".to_owned()
                    } else {
                        "所选 WSL 发行版未检测到 tmux，请在该发行版内安装 tmux。".to_owned()
                    }
                } else {
                    "本机未检测到可用 tmux，请安装 tmux 后重新检测。".to_owned()
                };
                col = col.child(inline_note(warn_msg, Tone::Amber, p));
            } else if let Some(ver) = e.version.as_deref() {
                col = col.child(inline_note(
                    format!("已就绪 · 直连用户默认 tmux（{ver}）"),
                    Tone::Green,
                    p,
                ));
            }
        }

        let cfg_toggle = cfg.clone();
        col = col.child(
            dev_card_surface(skin, p).overflow_hidden().child(
                view()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .px(px(12.0))
                    .py(px(10.0))
                    .child(
                        view()
                            .flex_col()
                            .gap(px(2.0))
                            .flex_1()
                            .min_w(px(0.0))
                            .child(
                                text("允许远程终端与会话")
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text_1),
                            )
                            .child(
                                text("开启后授权成员可直连本机默认 tmux 服务器并保留会话")
                                    .text_size(px(11.0))
                                    .text_color(p.text_3),
                            ),
                    )
                    .child(dev_switch(
                        "允许远程终端与会话",
                        move || enabled,
                        false,
                        skin,
                        p,
                        move |next| {
                            ui.send(Action::ConfigureTerminalProvider {
                                directory: String::new(),
                                distribution: cfg_toggle.distribution.clone(),
                                enabled: next,
                            });
                            ui.send(Action::SetLocalServiceEnabled {
                                service: AclService::Terminal,
                                enabled: next,
                            });
                        },
                    )),
            ),
        );

        // Windows WSL distribution selector (no private directory input!)
        if let Some(TerminalEnvironmentsDto { distributions, .. }) = env
            && !distributions.is_empty()
        {
            let active_distro = cfg.distribution.clone();
            let chips = distributions.into_iter().fold(
                view().flex_row().flex_wrap().gap(px(6.0)),
                |row, distro| {
                    let sel = active_distro.as_deref() == Some(distro.as_str());
                    let d_clone = distro.clone();
                    row.child(dev_chip_btn(distro, sel, false, p, move || {
                        ui.send(Action::ConfigureTerminalProvider {
                            directory: String::new(),
                            distribution: Some(d_clone.clone()),
                            enabled,
                        });
                        ui.show_toast(format!("已切换 WSL 发行版：{d_clone}"));
                    }))
                },
            );
            col = col
                .child(drawer_section_label("WSL 发行版", p))
                .child(drawer_card(skin, p).child(chips));
        }

        col = col.child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .child(drawer_section_label("按成员放行（减法控制）", p))
                .child(dev_hd_action_btn("重新检测", false, skin, p, move || {
                    ui.send(Action::LoadTerminalEnvironments);
                })),
        );

        if peers.is_empty() {
            col = col.child(inline_note("当前网络暂无其他成员设备。", Tone::Neutral, p));
        } else {
            let mut card = dev_card_surface(skin, p).flex_col().overflow_hidden();
            for (idx, (nid, name, online, allowed)) in peers.into_iter().enumerate() {
                card = card.child(
                    view()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(10.0))
                        .px(px(12.0))
                        .py(px(9.0))
                        .when(idx > 0, |v| v.border_t_1().border_t_color(p.border))
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .child(
                                    text(name)
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.text_1),
                                )
                                .child(
                                    text(if online { "在线" } else { "离线" })
                                        .text_size(px(11.0))
                                        .text_color(p.text_3),
                                ),
                        )
                        .child(dev_switch(
                            "放行该成员访问远程终端",
                            move || allowed,
                            false,
                            skin,
                            p,
                            move |next| {
                                ui.send(Action::SetLocalServicePeerRule {
                                    service: AclService::Terminal,
                                    peer: nid,
                                    allowed: next,
                                });
                            },
                        )),
                );
            }
            col = col.child(card);
        }

        col.into_element()
    })
    .into_element()
}

fn render_local_ports_drawer(ui: Ui, skin: PlatformSkin, p: UiPalette) -> AnyElement {
    let serve_proto = signal(ForwardProtocol::Tcp);
    let serve_port = signal(String::new());
    let serve_note = signal(String::new());
    let serve_peers = signal(BTreeSet::<NodeId>::new());
    let serve_err = signal(Option::<String>::None);

    let origin_draft = signal(String::new());
    let origin_err = signal(Option::<String>::None);

    let add_serve: Rc<dyn Fn()> = Rc::new(move || {
        let Some((target_addr, port)) = parse_remote_loopback_target(&serve_port.get_untracked())
        else {
            serve_err.set(Some("请输入有效本机回环端口（如 3000 或 127.0.0.1:3000）。".into()));
            return;
        };
        let proto = serve_proto.get_untracked();
        let (same_proto_cnt, all_member_ids) = ui.state.with_untracked(|s| {
            let cnt = s
                .host_features
                .as_ref()
                .and_then(|f| f.serve_rules.as_ref())
                .map(|list| {
                    list.iter()
                        .filter(|r| match proto {
                            ForwardProtocol::Tcp => r.protocol != ServeRuleProtocol::Udp,
                            ForwardProtocol::Udp => r.protocol == ServeRuleProtocol::Udp,
                        })
                        .count()
                })
                .unwrap_or(0);
            let members: Vec<NodeId> = s
                .devices
                .iter()
                .filter(|d| !d.own)
                .filter_map(|d| d.id.parse::<NodeId>().ok())
                .collect();
            (cnt, members)
        });
        if same_proto_cnt >= MAX_SERVE_PER_PROTO {
            serve_err.set(Some(format!(
                "{} 已达 {MAX_SERVE_PER_PROTO} 个回环目标上限。",
                proto.as_str().to_uppercase()
            )));
            return;
        }
        let chosen: Vec<NodeId> = serve_peers.with_untracked(|set| {
            all_member_ids
                .iter()
                .copied()
                .filter(|id| set.contains(id))
                .collect()
        });
        if chosen.is_empty() {
            serve_err.set(Some("请至少勾选 1 台允许访问的成员设备。".into()));
            return;
        }
        let note_trimmed = serve_note.get_untracked().trim().to_owned();
        let target = format!("{}://{target_addr}", proto.as_str());
        ui.send(Action::AddServeRule {
            target,
            label: (!note_trimmed.is_empty()).then_some(note_trimmed),
            allowed_peers: chosen,
        });
        serve_port.set(String::new());
        serve_note.set(String::new());
        serve_err.set(None);
        ui.show_toast(format!("已添加本机开放端口 :{port}"));
    });

    let add_origin: Rc<dyn Fn()> = Rc::new(move || {
        let raw = origin_draft.get_untracked();
        let norm = match terminal_launch::normalize_http_service_url(&raw) {
            Ok(url) => url,
            Err(err) => {
                origin_err.set(Some(err.to_owned()));
                return;
            }
        };
        let (mut origins, trust_roots_pem) = ui
            .state
            .with_untracked(|s| (local_web_origins(s), local_web_trust_roots_pem(s)));
        if origins.iter().any(|o| o == &norm) {
            origin_err.set(Some("该源站已在允许列表中。".into()));
            return;
        }
        origins.push(norm.clone());
        ui.send(Action::ConfigureWebOrigins {
            origins,
            trust_roots_pem,
        });
        origin_draft.set(String::new());
        origin_err.set(None);
        ui.show_toast(format!("已添加内网网页源站：{norm}"));
    });

    let master_memo = computed(move || ui.state.with(serve_master_state));
    let serve_rules_memo = computed(move || {
        ui.state.with(|s| {
            s.host_features
                .as_ref()
                .and_then(|f| f.serve_rules.clone())
                .unwrap_or_default()
        })
    });
    let members_memo = computed(move || {
        ui.state.with(|s| {
            s.devices
                .iter()
                .filter(|d| !d.own)
                .filter_map(|d| Some((d.id.parse::<NodeId>().ok()?, peer_display_name(d))))
                .collect::<Vec<_>>()
        })
    });
    let web_on_memo = computed(move || ui.state.with(local_web_enabled));
    let web_origins_memo = computed(move || ui.state.with(local_web_origins));

    let add_serve_enter = add_serve.clone();
    let add_serve_btn = add_serve.clone();
    let add_origin_enter = add_origin.clone();
    let add_origin_btn = add_origin.clone();

    view()
        .flex_col()
        .gap(px(10.0))
        // ---- Section 1: TCP/UDP Serve Whitelist ----
        .child(dynamic(move || {
            let master = master_memo.get();
            let master_on = master.effective_enabled();
            dev_card_surface(skin, p).overflow_hidden().child(
                view()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .px(px(12.0))
                    .py(px(10.0))
                    .child(
                        view()
                            .flex_col()
                            .gap(px(2.0))
                            .flex_1()
                            .min_w(px(0.0))
                            .child(
                                text("允许远端映射本机端口")
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text_1),
                            )
                            .child(
                                text("仅精确回环白名单内的 TCP/UDP 目标可被转发（每协议上限 32）")
                                    .text_size(px(11.0))
                                    .text_color(p.text_3),
                            ),
                    )
                    .child(dev_switch(
                        "允许远端映射本机端口",
                        move || master_on,
                        false,
                        skin,
                        p,
                        move |next| {
                            ui.send(Action::SetLocalServiceEnabled {
                                service: AclService::TcpForward,
                                enabled: next,
                            });
                            if master.has_udp_rules {
                                ui.send(Action::SetLocalServiceEnabled {
                                    service: AclService::UdpForward,
                                    enabled: next,
                                });
                            }
                        },
                    )),
            )
        }))
        .child(dynamic(move || {
            let (tcp_cnt, udp_cnt) = serve_rules_memo.with(|rules| {
                let tcp = rules
                    .iter()
                    .filter(|r| r.protocol != ServeRuleProtocol::Udp)
                    .count();
                let udp = rules
                    .iter()
                    .filter(|r| r.protocol == ServeRuleProtocol::Udp)
                    .count();
                (tcp, udp)
            });
            drawer_section_label(
                format!(
                    "TCP / UDP 回环白名单（TCP {tcp_cnt}/{MAX_SERVE_PER_PROTO} · UDP {udp_cnt}/{MAX_SERVE_PER_PROTO}）"
                ),
                p,
            )
        }))
        .child(
            drawer_card(skin, p)
                .child(dynamic(move || {
                    let cur_proto = serve_proto.get();
                    apple_seg_bar(p)
                        .child(apple_seg_item(
                            "TCP",
                            cur_proto == ForwardProtocol::Tcp,
                            move || serve_proto.set(ForwardProtocol::Tcp),
                            p,
                        ))
                        .child(apple_seg_item(
                            "UDP",
                            cur_proto == ForwardProtocol::Udp,
                            move || serve_proto.set(ForwardProtocol::Udp),
                            p,
                        ))
                }))
                .child(
                    view()
                        .flex_row()
                        .gap(px(6.0))
                        .child(
                            dev_drawer_input(
                                "本机端口",
                                "端口如 3000",
                                serve_port,
                                false,
                                Some(add_serve_enter),
                                skin,
                                p,
                            )
                            .w(px(108.0)),
                        )
                        .child(
                            dev_drawer_input(
                                "备注",
                                "服务备注",
                                serve_note,
                                false,
                                None,
                                skin,
                                p,
                            )
                            .flex_1()
                            .min_w(px(0.0)),
                        ),
                )
                .child(dynamic(move || {
                    let members = members_memo.get();
                    let chosen_peers = serve_peers.get();
                    let all_ids: Vec<NodeId> = members.iter().map(|(id, _)| *id).collect();
                    let all_selected =
                        !all_ids.is_empty() && all_ids.iter().all(|id| chosen_peers.contains(id));

                    let peer_chips = members.iter().fold(
                        view().flex_row().flex_wrap().gap(px(5.0)),
                        |row, (id, name)| {
                            let id_copy = *id;
                            let sel = chosen_peers.contains(&id_copy);
                            row.child(dev_chip_btn(name.clone(), sel, false, p, move || {
                                serve_peers.update(|set| {
                                    if !set.remove(&id_copy) {
                                        set.insert(id_copy);
                                    }
                                });
                                serve_err.set(None);
                            }))
                        },
                    );

                    view()
                        .flex_col()
                        .gap(px(6.0))
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .child(
                                    text("允许访问的设备")
                                        .text_size(px(11.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.text_2),
                                )
                                .child((!all_ids.is_empty()).then(|| {
                                    let ids_toggle = all_ids.clone();
                                    dev_hd_action_btn(
                                        if all_selected { "清空" } else { "全选成员" },
                                        false,
                                        skin,
                                        p,
                                        move || {
                                            serve_peers.update(|set| {
                                                if all_selected {
                                                    set.clear();
                                                } else {
                                                    set.extend(ids_toggle.iter().copied());
                                                }
                                            });
                                        },
                                    )
                                })),
                        )
                        .child(peer_chips)
                }))
                .child(dynamic(move || {
                    serve_err.get().map(|err| inline_note(err, Tone::Red, p))
                }))
                .child(
                    view()
                        .flex_row()
                        .justify_end()
                        .child(action_button_sm(
                            "添加白名单",
                            ButtonVariant::Primary,
                            p,
                            move || add_serve_btn(),
                        )),
                ),
        )
        .child(dynamic(move || {
            let serve_rules = serve_rules_memo.get();
            if serve_rules.is_empty() {
                return inline_note("尚未添加回环端口白名单目标。", Tone::Neutral, p).into_element();
            }
            let mut rules_card = dev_card_surface(skin, p).flex_col().overflow_hidden();
            for (idx, rule) in serve_rules.into_iter().enumerate() {
                let id_t = rule.id.clone();
                let id_rm = rule.id.clone();
                let on = rule.enabled;
                let proto_str = match rule.protocol {
                    ServeRuleProtocol::Tcp => "TCP",
                    ServeRuleProtocol::Udp => "UDP",
                    ServeRuleProtocol::WebTcp => "WEB",
                };
                let title = if rule.name.trim().is_empty() {
                    rule.target.to_string()
                } else {
                    rule.name.clone()
                };
                rules_card = rules_card.child(
                    view()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .px(px(12.0))
                        .py(px(9.0))
                        .when(idx > 0, |v| v.border_t_1().border_t_color(p.border))
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .child(
                                    text(title)
                                        .text_size(px(12.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.text_1)
                                        .truncate(),
                                )
                                .child(
                                    tabular_text(format!("{proto_str} · {}", rule.target))
                                        .text_size(px(11.0))
                                        .text_color(p.text_3)
                                        .truncate(),
                                ),
                        )
                        .child(
                            view()
                                .flex_row()
                                .flex_shrink_0()
                                .items_center()
                                .gap(px(6.0))
                                .child(dev_switch(
                                    "开关白名单规则",
                                    move || on,
                                    false,
                                    skin,
                                    p,
                                    move |next| {
                                        ui.send(Action::SetServeRuleEnabled {
                                            id: id_t.clone(),
                                            enabled: next,
                                        });
                                    },
                                ))
                                .child(action_button_xs(
                                    "移除",
                                    ButtonVariant::Danger,
                                    p,
                                    move || {
                                        ui.send(Action::RemoveServeRule { id: id_rm.clone() });
                                    },
                                )),
                        ),
                );
            }
            rules_card.into_element()
        }))
        // ---- Section 2: HTTP(S) Web Origins (Strictly Separated from TCP/UDP Serve) ----
        .child(dynamic(move || {
            let cnt = web_origins_memo.with(Vec::len);
            drawer_section_label(
                format!("本机内网网页源站（HTTP/HTTPS Origin · {cnt} 项）"),
                p,
            )
        }))
        .child(dynamic(move || {
            let web_on = web_on_memo.get();
            dev_card_surface(skin, p).overflow_hidden().child(
                view()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .px(px(12.0))
                    .py(px(10.0))
                    .child(
                        view()
                            .flex_col()
                            .gap(px(2.0))
                            .flex_1()
                            .min_w(px(0.0))
                            .child(
                                text("允许远端经本机访问内网网页")
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text_1),
                            )
                            .child(
                                text("按 Origin 独立授权，不占 TCP/UDP 端口转发配额")
                                    .text_size(px(11.0))
                                    .text_color(p.text_3),
                            ),
                    )
                    .child(dev_switch(
                        "允许远端经本机访问内网网页",
                        move || web_on,
                        false,
                        skin,
                        p,
                        move |next| {
                            ui.send(Action::SetLocalServiceEnabled {
                                service: AclService::Web,
                                enabled: next,
                            });
                        },
                    )),
            )
        }))
        .child(
            drawer_card(skin, p)
                .child(
                    view()
                        .flex_row()
                        .gap(px(6.0))
                        .child(
                            dev_drawer_input(
                                "允许代理的源站",
                                ":3000 或 http://192.168.1.1",
                                origin_draft,
                                false,
                                Some(add_origin_enter),
                                skin,
                                p,
                            )
                            .flex_1()
                            .min_w(px(0.0)),
                        )
                        .child(action_button_sm(
                            "添加",
                            ButtonVariant::Primary,
                            p,
                            move || add_origin_btn(),
                        )),
                )
                .child(dynamic(move || {
                    origin_err.get().map(|err| inline_note(err, Tone::Red, p))
                })),
        )
        .child(dynamic(move || {
            let web_origins = web_origins_memo.get();
            if web_origins.is_empty() {
                return inline_note("尚未配置允许代理的 HTTP(S) 内网源站。", Tone::Neutral, p)
                    .into_element();
            }
            let mut origins_card = dev_card_surface(skin, p).flex_col().overflow_hidden();
            for (idx, origin) in web_origins.iter().enumerate() {
                let origin_remove = origin.clone();
                origins_card = origins_card.child(
                    view()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .px(px(12.0))
                        .py(px(9.0))
                        .when(idx > 0, |v| v.border_t_1().border_t_color(p.border))
                        .child(
                            tabular_text(origin.clone())
                                .flex_1()
                                .min_w(px(0.0))
                                .text_size(px(12.0))
                                .text_color(p.text_1)
                                .truncate(),
                        )
                        .child(action_button_xs(
                            "移除",
                            ButtonVariant::Danger,
                            p,
                            move || {
                                let (current_origins, trust_roots_pem) = ui
                                    .state
                                    .with_untracked(|s| {
                                        (local_web_origins(s), local_web_trust_roots_pem(s))
                                    });
                                let next: Vec<String> = current_origins
                                    .into_iter()
                                    .filter(|o| o != &origin_remove)
                                    .collect();
                                ui.send(Action::ConfigureWebOrigins {
                                    origins: next,
                                    trust_roots_pem,
                                });
                                ui.show_toast(format!("已移除网页源站：{origin_remove}"));
                            },
                        )),
                );
            }
            origins_card.into_element()
        }))
        .into_element()
}

fn guest_service_label(service: AclService) -> &'static str {
    match service {
        AclService::Terminal => "仅远程终端",
        AclService::TcpForward => "仅 TCP 转发",
        AclService::UdpForward => "仅 UDP 转发",
        AclService::Web => "仅内网网页",
        AclService::Files => "仅文件传输",
        _ => "单服务访客",
    }
}

fn render_local_guests_drawer(ui: Ui, skin: PlatformSkin, p: UiPalette) -> AnyElement {
    let alias_draft = signal(String::new());
    let service_choice = signal(AclService::Terminal);
    let ttl_choice = signal(7_200u64);
    let copied_digest = signal(Option::<miocube_types::DigestId>::None);

    let receipt_banner = dynamic(move || {
        let (digest_id, _kind, secret) =
            ui.cached_one_shot_secret(Some(OneShotSecretKind::Guest))?;
        let secret = Rc::new(secret);
        let secret_copy = secret.clone();
        Some(
            view()
                .flex_col()
                .gap(px(8.0))
                .p(px(12.0))
                .rounded(px(if is_win11(skin) { 8.0 } else { 12.0 }))
                .bg(p.accent_soft)
                .border_1()
                .border_color(p.accent_border)
                .child(
                    text("临时访客链接已生成（仅显示一次）")
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_1),
                )
                .child(
                    view()
                        .flex_row()
                        .gap(px(6.0))
                        .child(dynamic(move || {
                            let sref = secret_copy.clone();
                            let is_copied = copied_digest.get() == Some(digest_id);
                            action_button_xs(
                                if is_copied {
                                    "已复制 · 再次复制"
                                } else {
                                    "复制访客链接"
                                },
                                ButtonVariant::Primary,
                                p,
                                move || {
                                    let res = copy_local_only_secret(sref.as_str());
                                    if res.is_ok() {
                                        copied_digest.set(Some(digest_id));
                                        ui.show_toast("已安全复制访客链接到本机剪贴板".into());
                                    } else if let Err(err) = res {
                                        ui.show_toast(err.to_owned());
                                    }
                                },
                            )
                        }))
                        .child(action_button_xs(
                            "关闭提示",
                            ButtonVariant::Secondary,
                            p,
                            move || {
                                copied_digest.set(None);
                                ui.clear_one_shot_secret();
                            },
                        )),
                ),
        )
    });

    let gate_memo = computed(move || {
        let chosen_svc = service_choice.get();
        ui.state.with(|s| {
            let is_admin = local_is_admin(s);
            let svc_enabled = local_guest_service_enabled(s, chosen_svc);
            (is_admin, svc_enabled)
        })
    });

    let guests_memo = computed(move || {
        ui.state.with(|s| {
            s.host_features
                .as_ref()
                .and_then(|f| f.guests.clone())
                .unwrap_or_default()
        })
    });

    let issue_section = view()
        .flex_col()
        .gap(px(10.0))
        .child(drawer_section_label("签发限时访客链接", p))
        .child(
            drawer_card(skin, p)
                .child(dev_drawer_input(
                    "访客备注",
                    "访客备注（如 合作方临时调试）",
                    alias_draft,
                    false,
                    None,
                    skin,
                    p,
                ))
                .child(dynamic(move || {
                    let cur_svc = service_choice.get();
                    view()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(5.0))
                        .child(dev_chip_btn(
                            "仅远程终端",
                            cur_svc == AclService::Terminal,
                            false,
                            p,
                            move || service_choice.set(AclService::Terminal),
                        ))
                        .child(dev_chip_btn(
                            "仅 TCP 转发",
                            cur_svc == AclService::TcpForward,
                            false,
                            p,
                            move || service_choice.set(AclService::TcpForward),
                        ))
                        .child(dev_chip_btn(
                            "仅内网网页",
                            cur_svc == AclService::Web,
                            false,
                            p,
                            move || service_choice.set(AclService::Web),
                        ))
                }))
                .child(dynamic(move || {
                    let cur_ttl = ttl_choice.get();
                    view()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(5.0))
                        .child(dev_chip_btn("1 小时", cur_ttl == 3_600, false, p, move || {
                            ttl_choice.set(3_600)
                        }))
                        .child(dev_chip_btn("2 小时", cur_ttl == 7_200, false, p, move || {
                            ttl_choice.set(7_200)
                        }))
                        .child(dev_chip_btn(
                            "24 小时",
                            cur_ttl == 86_400,
                            false,
                            p,
                            move || ttl_choice.set(86_400),
                        ))
                }))
                .child(dynamic(move || {
                    let (is_admin, svc_enabled) = gate_memo.get();
                    let can_issue = is_admin && svc_enabled;
                    let gate_note = if !is_admin {
                        Some("仅网络管理员可签发或吊销访客链接。")
                    } else if !svc_enabled {
                        Some("所选本机服务尚未开启，请先启用对应本机入站服务后再签发访客链接。")
                    } else {
                        None
                    };
                    view()
                        .flex_col()
                        .gap(px(8.0))
                        .child(gate_note.map(|msg| inline_note(msg, Tone::Amber, p)))
                        .child(
                            view()
                                .flex_row()
                                .justify_end()
                                .child(
                                    action_button_sm(
                                        "生成访客链接",
                                        ButtonVariant::Primary,
                                        p,
                                        move || {
                                            let svc = service_choice.get_untracked();
                                            let (admin_ok, enabled_ok) =
                                                ui.state.with_untracked(|s| {
                                                    (
                                                        local_is_admin(s),
                                                        local_guest_service_enabled(s, svc),
                                                    )
                                                });
                                            if !admin_ok {
                                                ui.show_toast(
                                                    "仅网络管理员可签发访客链接".into(),
                                                );
                                                return;
                                            }
                                            if !enabled_ok {
                                                ui.show_toast(
                                                    "请先开启所选本机入站服务后再签发访客链接"
                                                        .into(),
                                                );
                                                return;
                                            }
                                            let alias =
                                                alias_draft.get_untracked().trim().to_owned();
                                            ui.send(Action::CreateGuest {
                                                alias: (!alias.is_empty()).then_some(alias),
                                                service: svc,
                                                ttl_secs: ttl_choice.get_untracked(),
                                            });
                                            alias_draft.set(String::new());
                                        },
                                    )
                                    .disabled(!can_issue),
                                ),
                        )
                })),
        );

    let guests_list = dynamic(move || {
        let now = now_ms();
        let guests = guests_memo.get();
        let is_admin = gate_memo.with(|(a, _)| *a);

        let mut col = view()
            .flex_col()
            .gap(px(10.0))
            .child(drawer_section_label(
                format!("当前访客链接 ({})", guests.len()),
                p,
            ));

        if guests.is_empty() {
            col = col.child(inline_note("暂无生效中的访客链接。", Tone::Neutral, p));
        } else {
            let mut list_card = dev_card_surface(skin, p).flex_col().overflow_hidden();
            for (idx, g) in guests.into_iter().enumerate() {
                let expired = g.expires_at_unix_ms <= now;
                let (st_lbl, st_tone) = if g.ended {
                    ("已结束", Tone::Neutral)
                } else if expired {
                    ("已过期", Tone::Neutral)
                } else if g.active {
                    ("生效中", Tone::Green)
                } else {
                    ("待绑定", Tone::Blue)
                };
                let id = g.id;
                let title = g.alias.unwrap_or_else(|| "临时访客".to_owned());
                list_card = list_card.child(
                    view()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .px(px(12.0))
                        .py(px(9.0))
                        .when(idx > 0, |v| v.border_t_1().border_t_color(p.border))
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.0))
                                        .child(
                                            text(title)
                                                .text_size(px(12.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(p.text_1)
                                                .truncate(),
                                        )
                                        .child(badge(st_lbl, st_tone, p)),
                                )
                                .child(
                                    tabular_text(format!(
                                        "{} · {}",
                                        guest_service_label(g.service),
                                        remaining_label(g.expires_at_unix_ms, now)
                                    ))
                                    .text_size(px(11.0))
                                    .text_color(p.text_3),
                                ),
                        )
                        .child((is_admin && !expired && !g.ended).then(|| {
                            action_button_xs("吊销", ButtonVariant::Danger, p, move || {
                                ui.send(Action::RevokeGuest { id });
                                ui.show_toast("已吊销访客链接".into());
                            })
                        })),
                );
            }
            col = col.child(list_card);
        }

        col.into_element()
    });

    view()
        .flex_col()
        .gap(px(10.0))
        .child(receipt_banner)
        .child(issue_section)
        .child(guests_list)
        .into_element()
}

fn render_all_peers_drawer(ui: Ui, skin: PlatformSkin, p: UiPalette) -> AnyElement {
    dynamic(move || {
        let peers = ui.state.with(|s| {
            s.devices
                .iter()
                .filter(|d| !d.own)
                .filter_map(|d| {
                    let caps = peer_dev_caps(s, d);
                    let (raw, conn, _) = crate::devices_v3::device_connection(s, d);
                    if !(conn || raw == "链路状态未报告") || !caps.any() {
                        return None;
                    }
                    let (route, is_relay) = compact_route_label(&raw);
                    let ws_cnt = s
                        .terminal_workspaces
                        .get(&d.id)
                        .map(|w| w.workspaces.len())
                        .unwrap_or(0);
                    Some((d.id.clone(), peer_display_name(d), route, is_relay, caps.term, ws_cnt))
                })
                .collect::<Vec<_>>()
        });
        if peers.is_empty() {
            return inline_note("当前无在线开发设备。", Tone::Neutral, p).into_element();
        }
        let mut card = dev_card_surface(skin, p).flex_col().overflow_hidden();
        for (idx, (id, name, route, is_relay, has_term, ws_cnt)) in peers.into_iter().enumerate() {
            let id_open = id.clone();
            let name_term = name.clone();
            card = card.child(
                view()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .px(px(12.0))
                    .py(px(9.0))
                    .when(idx > 0, |v| v.border_t_1().border_t_color(p.border))
                    .hover(move |s| s.bg(p.bg_subtle))
                    .child(
                        button()
                            .accessibility_label(Some(SharedString::from(format!("查看 {name}"))))
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .flex_1()
                            .min_w(px(0.0))
                            .bg(Color::TRANSPARENT)
                            .on_press(move || ui.dev_drawer.set(Some(DevDrawer::Peer(id_open.clone()))))
                            .child(
                                view()
                                    .size(px(7.0))
                                    .flex_shrink_0()
                                    .rounded_full()
                                    .bg(if is_relay { p.amber } else { p.green }),
                            )
                            .child(
                                view()
                                    .flex_col()
                                    .items_start()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .child(
                                        text(name)
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text_1)
                                            .truncate(),
                                    )
                                    .child(
                                        tabular_text(format!("{route} · {ws_cnt} 会话"))
                                            .text_size(px(11.0))
                                            .text_color(p.text_3)
                                            .truncate(),
                                    ),
                            ),
                    )
                    .child(has_term.then(|| {
                        dev_hd_action_btn("终端", false, skin, p, move || {
                            launch_terminal_action(ui, &name_term, None)
                        })
                    })),
            );
        }
        card.into_element()
    })
    .into_element()
}

fn render_all_sessions_drawer(ui: Ui, skin: PlatformSkin, p: UiPalette) -> AnyElement {
    let confirm_kill = signal(Option::<(String, String)>::None);
    dynamic(move || {
        let sessions = ui.state.with(|s| {
            let mut out = Vec::new();
            for d in s.devices.iter().filter(|d| !d.own) {
                let (raw, conn, _) = crate::devices_v3::device_connection(s, d);
                if !(conn || raw == "链路状态未报告") {
                    continue;
                }
                let (route, _) = compact_route_label(&raw);
                let pname = peer_display_name(d);
                if let Some(ws_info) = s.terminal_workspaces.get(&d.id) {
                    for ws in &ws_info.workspaces {
                        out.push((d.id.clone(), pname.clone(), route.clone(), ws.clone()));
                    }
                }
            }
            out
        });
        if sessions.is_empty() {
            return inline_note("暂无运行中的会话。", Tone::Neutral, p).into_element();
        }
        let cf = confirm_kill.get();
        let mut card = dev_card_surface(skin, p).flex_col().overflow_hidden();
        for (idx, (pid, pname, route, ws)) in sessions.into_iter().enumerate() {
            let is_cf = cf
                .as_ref()
                .is_some_and(|(cp, cw)| cp == &pid && cw == &ws);
            if is_cf {
                let pid_k = pid.clone();
                let ws_k = ws.clone();
                card = card.child(
                    view()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(6.0))
                        .px(px(12.0))
                        .py(px(9.0))
                        .bg(p.red_soft)
                        .when(idx > 0, |v| v.border_t_1().border_t_color(p.red_border))
                        .child(
                            tabular_text(format!("结束 {pname} · {ws}？"))
                                .flex_1()
                                .min_w(px(0.0))
                                .text_size(px(12.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.red_ink)
                                .truncate(),
                        )
                        .child(
                            view()
                                .flex_row()
                                .gap(px(4.0))
                                .child(action_button_xs(
                                    "取消",
                                    ButtonVariant::Secondary,
                                    p,
                                    move || confirm_kill.set(None),
                                ))
                                .child(action_button_xs(
                                    "确认结束",
                                    ButtonVariant::Danger,
                                    p,
                                    move || {
                                        ui.send(Action::EndTerminalWorkspace {
                                            peer: pid_k.clone(),
                                            workspace: ws_k.clone(),
                                        });
                                        ui.show_toast(format!("已请求结束会话「{ws_k}」"));
                                        confirm_kill.set(None);
                                    },
                                )),
                        ),
                );
            } else {
                let attach_p = pname.clone();
                let attach_w = ws.clone();
                let copy_p = pname.clone();
                let copy_w = ws.clone();
                let ask_p = pid.clone();
                let ask_w = ws.clone();
                card = card.child(
                    view()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .px(px(12.0))
                        .py(px(9.0))
                        .when(idx > 0, |v| v.border_t_1().border_t_color(p.border))
                        .hover(move |s| s.bg(p.bg_subtle))
                        .child(
                            button()
                                .accessibility_label(Some(SharedString::from(format!(
                                    "接回 {pname} 会话 {ws}"
                                ))))
                                .flex_col()
                                .items_start()
                                .flex_1()
                                .min_w(px(0.0))
                                .bg(Color::TRANSPARENT)
                                .on_press(move || {
                                    launch_terminal_action(ui, &attach_p, Some(&attach_w))
                                })
                                .child(
                                    tabular_text(ws.clone())
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.text_1)
                                        .truncate(),
                                )
                                .child(
                                    text(format!("{pname} · {route}"))
                                        .text_size(px(11.0))
                                        .text_color(p.text_3)
                                        .truncate(),
                                ),
                        )
                        .child(
                            view()
                                .flex_row()
                                .flex_shrink_0()
                                .gap(px(4.0))
                                .child(action_button_xs(
                                    "复制",
                                    ButtonVariant::Secondary,
                                    p,
                                    move || {
                                        let cmd = terminal_launch::ssh_command_string(
                                            &copy_p,
                                            Some(&copy_w),
                                        );
                                        let _ = set_clipboard_text(cmd.clone());
                                        ui.show_toast(format!("已复制：{cmd}"));
                                    },
                                ))
                                .child(action_button_xs(
                                    "结束",
                                    ButtonVariant::Danger,
                                    p,
                                    move || confirm_kill.set(Some((ask_p.clone(), ask_w.clone()))),
                                )),
                        ),
                );
            }
        }
        card.into_element()
    })
    .into_element()
}

fn render_all_forwards_drawer(ui: Ui, skin: PlatformSkin, p: UiPalette) -> AnyElement {
    let rev = signal(0u64);
    dynamic(move || {
        let _ = rev.get();
        let list = ui.state.with(|s| {
            let active = s
                .host_features
                .as_ref()
                .and_then(|f| f.forward_rules.as_deref())
                .unwrap_or(&[]);
            let paused = paused_forwards_snapshot(active);
            let mut out = Vec::with_capacity(active.len() + paused.len());
            for r in active {
                let proto = if r.protocol.eq_ignore_ascii_case("udp") {
                    ForwardProtocol::Udp
                } else {
                    ForwardProtocol::Tcp
                };
                out.push(UnifiedForwardItem {
                    id: r.id.clone(),
                    peer: r.peer,
                    bind_addr: r.bind_addr.clone(),
                    target: r.target.clone(),
                    protocol: proto,
                    active: true,
                    last_error: r.last_error.clone(),
                });
            }
            for r in paused {
                out.push(UnifiedForwardItem {
                    id: r.id,
                    peer: r.peer,
                    bind_addr: r.bind_addr,
                    target: r.target,
                    protocol: r.protocol,
                    active: false,
                    last_error: None,
                });
            }
            out
        });
        if list.is_empty() {
            return inline_note("暂无端口映射规则。", Tone::Neutral, p).into_element();
        }
        let active_cnt = list.iter().filter(|f| f.active).count();
        let mut card = dev_card_surface(skin, p).flex_col().overflow_hidden();
        for (idx, item) in list.into_iter().enumerate() {
            let peer_str = item.peer.to_string();
            let peer_name = ui
                .state
                .with_untracked(|s| ssh_target_for_peer(s, &peer_str));
            let lport = short_target_port(&item.bind_addr);
            let rport = short_target_port(&item.target);
            let is_active = item.active;
            let rule_t = item.clone();
            let edit_id = item.id.clone();
            let sub = if let Some(err) = item.last_error.as_deref() {
                format!(
                    "{} · {}",
                    item.protocol.as_str().to_uppercase(),
                    crate::sanitize_diagnostic_text(err)
                )
            } else {
                format!("{} · {}", item.protocol.as_str().to_uppercase(), item.target)
            };
            card = card.child(
                view()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .px(px(12.0))
                    .py(px(9.0))
                    .when(idx > 0, |v| v.border_t_1().border_t_color(p.border))
                    .child(
                        view()
                            .flex_col()
                            .flex_1()
                            .min_w(px(0.0))
                            .child(
                                tabular_text(format!(":{lport} → {peer_name}:{rport}"))
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text_1)
                                    .truncate(),
                            )
                            .child(
                                text(sub)
                                    .text_size(px(11.0))
                                    .text_color(if item.last_error.is_some() {
                                        p.amber_ink
                                    } else {
                                        p.text_3
                                    })
                                    .truncate(),
                            ),
                    )
                    .child(
                        view()
                            .flex_row()
                            .flex_shrink_0()
                            .items_center()
                            .gap(px(6.0))
                            .child(dev_switch(
                                "切换端口映射",
                                move || is_active,
                                false,
                                skin,
                                p,
                                move |next| {
                                    if !next {
                                        record_paused_forward(PausedForwardRule {
                                            id: rule_t.id.clone(),
                                            peer: rule_t.peer,
                                            bind_addr: rule_t.bind_addr.clone(),
                                            target: rule_t.target.clone(),
                                            protocol: rule_t.protocol,
                                        });
                                        ui.send(Action::StopForward {
                                            id: rule_t.id.clone(),
                                        });
                                    } else {
                                        if active_cnt >= MAX_ACTIVE_FORWARDS {
                                            ui.show_toast("已达 8 条活跃映射上限".into());
                                            return;
                                        }
                                        let _ = remove_paused_forward(&rule_t.id);
                                        ui.send(Action::StartForward {
                                            peer: rule_t.peer,
                                            bind_addr: rule_t.bind_addr.clone(),
                                            target: rule_t.target.clone(),
                                            protocol: rule_t.protocol,
                                        });
                                    }
                                    rev.update(|n| *n = n.wrapping_add(1));
                                },
                            ))
                            .child(dev_hd_action_btn("编辑", false, skin, p, move || {
                                ui.dev_drawer
                                    .set(Some(DevDrawer::EditForward(Some(edit_id.clone()))))
                            })),
                    ),
            );
        }
        card.into_element()
    })
    .into_element()
}

// ============================================================================
// Preserved `Overlay::Dev*` Modal Entrypoints (Skin-Adaptive Opaque Surfaces)
// ============================================================================

pub(crate) fn render_new_terminal_sheet(ui: Ui, peer: String, p: UiPalette) -> AnyElement {
    let skin = ui.skin();
    let target_name = ui.state.with_untracked(|s| ssh_target_for_peer(s, &peer));
    let draft = signal(String::new());
    let err_msg = signal(Option::<String>::None);

    let peer_for_create = peer.clone();
    let submit: Rc<dyn Fn()> = Rc::new(move || {
        let raw = draft.get_untracked();
        let trimmed = raw.trim();
        let existing = ui.state.with_untracked(|s| {
            s.terminal_workspaces
                .get(&peer_for_create)
                .map(|w| w.workspaces.clone())
                .unwrap_or_default()
        });
        if existing.len() >= MAX_WORKSPACES_PER_PEER {
            err_msg.set(Some("该设备已达 16 个会话上限。".into()));
            return;
        }
        let ws_opt = if trimmed.is_empty() {
            None
        } else {
            if let Err(err) = validate_workspace_name(trimmed) {
                err_msg.set(Some(err.to_owned()));
                return;
            }
            if existing.iter().any(|w| w == trimmed) {
                err_msg.set(Some(format!("会话「{trimmed}」已存在。")));
                return;
            }
            Some(trimmed.to_owned())
        };
        ui.send(Action::CreateTerminalWorkspace {
            peer: peer_for_create.clone(),
            workspace: ws_opt,
        });
        ui.show_toast("正在创建并打开会话…".into());
        err_msg.set(None);
        ui.close_overlay();
    });

    let submit_enter = submit.clone();
    let submit_btn = submit.clone();
    let preview_target = target_name.clone();

    let body = view()
        .flex_col()
        .gap(px(10.0))
        .child(
            drawer_card(skin, p)
                .child(
                    text("会话名称（留空将由远端 tmux 自动分配原生名）")
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_1),
                )
                .child(dev_drawer_input(
                    "会话名称",
                    "例如 api-prod / logs（留空自动命名）",
                    draft,
                    true,
                    Some(submit_enter),
                    skin,
                    p,
                ))
                .child(
                    text("创建后会保留远端 tmux 会话，关闭本地终端窗口仅分离附着。")
                        .text_size(px(11.5))
                        .text_color(p.text_3),
                ),
        )
        .child(
            view()
                .px(px(12.0))
                .py(px(9.0))
                .rounded(px(if is_win11(skin) { 6.0 } else { 10.0 }))
                .bg(p.bg_well)
                .border_1()
                .border_color(p.border)
                .child(
                    tabular_text(move || {
                        let raw = draft.get();
                        let trimmed = raw.trim();
                        let ws = (!trimmed.is_empty()).then_some(trimmed);
                        terminal_launch::ssh_command_string(&preview_target, ws)
                    })
                    .text_size(px(12.0))
                    .text_color(p.text_2),
                ),
        )
        .child(dynamic(move || {
            err_msg.get().map(|err| inline_note(err, Tone::Red, p))
        }))
        .into_element();

    let footer = view()
        .flex_row()
        .items_center()
        .justify_end()
        .gap(px(8.0))
        .child(action_button(
            "取消",
            ButtonVariant::Secondary,
            true,
            move || ui.close_overlay(),
            p,
        ))
        .child(action_button(
            "创建并打开",
            ButtonVariant::Primary,
            true,
            move || submit_btn(),
            p,
        ))
        .into_element();

    skin_modal_shell(
        skin,
        format!("{target_name} · 新建会话"),
        468.0,
        body,
        footer,
        move || ui.close_overlay(),
        p,
    )
}

pub(crate) fn render_kill_tmux_sheet(
    ui: Ui,
    peer: String,
    workspace: String,
    p: UiPalette,
) -> AnyElement {
    let skin = ui.skin();
    let host_name = ui.state.with_untracked(|s| ssh_target_for_peer(s, &peer));
    let peer_confirm = peer.clone();
    let ws_confirm = workspace.clone();

    let body = view()
        .flex_col()
        .gap(px(6.0))
        .px(px(14.0))
        .py(px(12.0))
        .rounded(px(if is_win11(skin) { 6.0 } else { 12.0 }))
        .bg(p.red_soft)
        .border_1()
        .border_color(p.red_border)
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(dev_icon(UiIcon::Warning, 15.0, p.red, skin))
                .child(
                    text(format!("即将终止会话「{workspace}」"))
                        .text_size(px(13.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.red_ink),
                ),
        )
        .child(
            text("· 关闭本地终端窗口仅断开连接（detach），远端会话会继续在后台运行。")
                .text_size(px(12.0))
                .text_color(p.red_ink),
        )
        .child(
            text(format!(
                "· 确认后将终止远端 tmux 会话「{workspace}」内所有窗口及正在运行的进程，且无法恢复。"
            ))
            .text_size(px(12.0))
            .text_color(p.red_ink),
        )
        .into_element();

    let footer = view()
        .flex_row()
        .items_center()
        .justify_end()
        .gap(px(8.0))
        .child(action_button(
            "保留会话",
            ButtonVariant::Secondary,
            true,
            move || ui.close_overlay(),
            p,
        ))
        .child(action_button(
            "确认结束",
            ButtonVariant::Danger,
            true,
            move || {
                ui.send(Action::EndTerminalWorkspace {
                    peer: peer_confirm.clone(),
                    workspace: ws_confirm.clone(),
                });
                ui.show_toast(format!("已请求结束会话 {ws_confirm}"));
                ui.close_overlay();
            },
            p,
        ))
        .into_element();

    skin_modal_shell(
        skin,
        format!("结束远端会话 · {host_name}"),
        420.0,
        body,
        footer,
        move || ui.close_overlay(),
        p,
    )
}

pub(crate) fn render_add_forward_sheet(ui: Ui, p: UiPalette) -> AnyElement {
    let skin = ui.skin();
    let initial_peer = ui.state.with_untracked(|s| {
        let mut fallback = None;
        for d in s.devices.iter().filter(|d| !d.own) {
            if d.id.parse::<NodeId>().is_ok() {
                if fallback.is_none() {
                    fallback = Some(d.id.clone());
                }
                let (_, connected, _) = crate::devices_v3::device_connection(s, d);
                if connected {
                    return d.id.clone();
                }
            }
        }
        fallback.unwrap_or_default()
    });
    let initial_local_port = ui.state.with_untracked(|s| {
        let existing = s
            .host_features
            .as_ref()
            .and_then(|f| f.forward_rules.as_deref())
            .unwrap_or(&[]);
        suggest_local_port(existing, 15432).to_string()
    });

    let selected_peer = signal(initial_peer);
    let protocol = signal(ForwardProtocol::Tcp);
    let remote_port = signal(String::from("5432"));
    let local_port = signal(initial_local_port);
    let error = signal(Option::<String>::None);

    let remote_devices = computed(move || {
        ui.state.with(|s| {
            s.devices
                .iter()
                .filter(|d| !d.own && d.id.parse::<NodeId>().is_ok())
                .map(|d| (d.id.clone(), peer_display_name(d)))
                .collect::<Vec<_>>()
        })
    });

    let submit: Rc<dyn Fn()> = Rc::new(move || {
        let peer_raw = selected_peer.get_untracked();
        let Ok(peer) = peer_raw.parse::<NodeId>() else {
            error.set(Some("请先选择一台有效的目标设备。".into()));
            return;
        };
        let Some((target, rport)) = parse_remote_loopback_target(&remote_port.get_untracked())
        else {
            error.set(Some("远端端口需为 1–65535 之间的整数。".into()));
            return;
        };
        let Some(lport) = parse_port_strict(&local_port.get_untracked()) else {
            error.set(Some("本机端口需为 1–65535 之间的整数。".into()));
            return;
        };
        let proto = protocol.get_untracked();
        let peer_name = ui
            .state
            .with_untracked(|s| crate::peer_label(&s.devices, &peer.to_string()));
        ui.send(Action::StartForward {
            peer,
            bind_addr: format!("127.0.0.1:{lport}"),
            target,
            protocol: proto,
        });
        ui.show_toast(format!("已添加转发 127.0.0.1:{lport} → {peer_name}:{rport}"));
        error.set(None);
        ui.close_overlay();
    });

    let submit_remote = submit.clone();
    let submit_local = submit.clone();
    let submit_btn = submit.clone();

    let body = view()
        .flex_col()
        .gap(px(10.0))
        .child(
            drawer_card(skin, p)
                .child(drawer_section_label("目标设备", p))
                .child(dynamic(move || {
                    let devices = remote_devices.get();
                    let cur = selected_peer.get();
                    if devices.is_empty() {
                        return text("当前网络暂无可选的远端设备。")
                            .text_size(px(12.0))
                            .text_color(p.text_3)
                            .into_element();
                    }
                    devices
                        .into_iter()
                        .fold(
                            view().flex_row().flex_wrap().gap(px(6.0)),
                            |row, (id, label)| {
                                let sel = cur == id;
                                row.child(dev_chip_btn(label, sel, false, p, move || {
                                    selected_peer.set(id.clone());
                                    error.set(None);
                                }))
                            },
                        )
                        .into_element()
                }))
                .child(drawer_section_label("传输协议", p))
                .child(dynamic(move || {
                    let cur = protocol.get();
                    apple_seg_bar(p)
                        .child(apple_seg_item(
                            "TCP",
                            cur == ForwardProtocol::Tcp,
                            move || protocol.set(ForwardProtocol::Tcp),
                            p,
                        ))
                        .child(apple_seg_item(
                            "UDP",
                            cur == ForwardProtocol::Udp,
                            move || protocol.set(ForwardProtocol::Udp),
                            p,
                        ))
                }))
                .child(
                    view()
                        .flex_row()
                        .gap(px(8.0))
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(4.0))
                                .child(drawer_section_label("远端端口", p))
                                .child(dev_drawer_input(
                                    "远端端口",
                                    "1–65535",
                                    remote_port,
                                    false,
                                    Some(submit_remote),
                                    skin,
                                    p,
                                )),
                        )
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(4.0))
                                .child(drawer_section_label("本机端口", p))
                                .child(dev_drawer_input(
                                    "本机端口",
                                    "1–65535",
                                    local_port,
                                    false,
                                    Some(submit_local),
                                    skin,
                                    p,
                                )),
                        ),
                ),
        )
        .child(dynamic(move || {
            let lport = parse_port_strict(&local_port.get())?;
            let collides = ui.state.with(|s| {
                s.host_features
                    .as_ref()
                    .and_then(|f| f.forward_rules.as_ref())
                    .is_some_and(|rules| {
                        rules.iter().any(|r| extract_port(&r.bind_addr) == Some(lport))
                    })
            });
            collides.then(|| {
                inline_note(
                    format!("本机端口 :{lport} 已被现有转发规则占用，请换一个可用端口。"),
                    Tone::Amber,
                    p,
                )
            })
        }))
        .child(dynamic(move || {
            error.get().map(|err| inline_note(err, Tone::Red, p))
        }))
        .into_element();

    let footer = view()
        .flex_row()
        .items_center()
        .justify_end()
        .gap(px(8.0))
        .child(action_button(
            "取消",
            ButtonVariant::Secondary,
            true,
            move || ui.close_overlay(),
            p,
        ))
        .child(action_button(
            "创建并开始监听",
            ButtonVariant::Primary,
            true,
            move || submit_btn(),
            p,
        ))
        .into_element();

    skin_modal_shell(
        skin,
        "新建端口映射",
        468.0,
        body,
        footer,
        move || ui.close_overlay(),
        p,
    )
}

pub(crate) fn render_add_serve_sheet(ui: Ui, p: UiPalette) -> AnyElement {
    let skin = ui.skin();
    let protocol = signal(ForwardProtocol::Tcp);
    let local_port = signal(String::from("3000"));
    let note = signal(String::new());
    let selected_peers = signal(BTreeSet::<NodeId>::new());
    let sync_acl = signal(true);
    let error = signal(Option::<String>::None);

    let member_peers = computed(move || {
        ui.state.with(|s| {
            s.devices
                .iter()
                .filter(|d| !d.own)
                .filter_map(|d| Some((d.id.parse::<NodeId>().ok()?, peer_display_name(d))))
                .collect::<Vec<_>>()
        })
    });
    let acl_gap_info = computed(move || {
        let proto = protocol.get();
        let svc = match proto {
            ForwardProtocol::Tcp => AclService::TcpForward,
            ForwardProtocol::Udp => AclService::UdpForward,
        };
        let chosen: Vec<NodeId> = selected_peers.with(|set| set.iter().copied().collect());
        ui.state.with(|s| {
            let (_, master_on, missing_peers) = local_service_acl_gaps(s, svc, &chosen);
            (proto, master_on, missing_peers.len())
        })
    });

    let submit: Rc<dyn Fn()> = Rc::new(move || {
        let Some(port) = parse_port_strict(&local_port.get_untracked()) else {
            error.set(Some("本机端口需为 1–65535 之间的整数。".into()));
            return;
        };
        let allowed_peers: Vec<NodeId> = member_peers.with_untracked(|peers| {
            selected_peers.with_untracked(|chosen| {
                peers
                    .iter()
                    .filter(|(id, _)| chosen.contains(id))
                    .map(|(id, _)| *id)
                    .collect()
            })
        });
        if allowed_peers.is_empty() {
            error.set(Some("请至少勾选 1 台允许访问的设备。".into()));
            return;
        }
        let proto = protocol.get_untracked();
        let svc = match proto {
            ForwardProtocol::Tcp => AclService::TcpForward,
            ForwardProtocol::Udp => AclService::UdpForward,
        };
        let should_sync = sync_acl.get_untracked();
        let (_, master_on, missing_peers) = ui
            .state
            .with_untracked(|s| local_service_acl_gaps(s, svc, &allowed_peers));
        let target = format!("{}://127.0.0.1:{port}", proto.as_str());
        let label_raw = note.get_untracked().trim().to_owned();
        let count = allowed_peers.len();
        ui.send(Action::AddServeRule {
            target,
            label: (!label_raw.is_empty()).then_some(label_raw),
            allowed_peers,
        });
        if should_sync {
            if !master_on {
                ui.send(Action::SetLocalServiceEnabled {
                    service: svc,
                    enabled: true,
                });
            }
            for peer in missing_peers {
                ui.send(Action::SetLocalServicePeerRule {
                    service: svc,
                    peer,
                    allowed: true,
                });
            }
        }
        ui.show_toast(format!("已添加开放端口 :{port}（授权 {count} 台设备）"));
        error.set(None);
        ui.close_overlay();
    });

    let submit_port = submit.clone();
    let submit_note = submit.clone();
    let submit_btn = submit.clone();

    let body = view()
        .flex_col()
        .gap(px(10.0))
        .child(
            drawer_card(skin, p)
                .child(drawer_section_label("传输协议", p))
                .child(dynamic(move || {
                    let cur = protocol.get();
                    apple_seg_bar(p)
                        .child(apple_seg_item(
                            "TCP",
                            cur == ForwardProtocol::Tcp,
                            move || protocol.set(ForwardProtocol::Tcp),
                            p,
                        ))
                        .child(apple_seg_item(
                            "UDP",
                            cur == ForwardProtocol::Udp,
                            move || protocol.set(ForwardProtocol::Udp),
                            p,
                        ))
                }))
                .child(
                    view()
                        .flex_row()
                        .gap(px(8.0))
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(4.0))
                                .child(drawer_section_label("本机端口", p))
                                .child(dev_drawer_input(
                                    "本机端口",
                                    "1–65535",
                                    local_port,
                                    true,
                                    Some(submit_port),
                                    skin,
                                    p,
                                )),
                        )
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(4.0))
                                .child(drawer_section_label("服务备注", p))
                                .child(dev_drawer_input(
                                    "服务备注",
                                    "如 Dev API",
                                    note,
                                    false,
                                    Some(submit_note),
                                    skin,
                                    p,
                                )),
                        ),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(drawer_section_label("允许访问的设备", p))
                        .child(dynamic(move || {
                            let count = selected_peers.with(BTreeSet::len);
                            if count == 0 {
                                badge("请至少勾选 1 台", Tone::Amber, p)
                            } else {
                                badge(format!("已选 {count} 台"), Tone::Blue, p)
                            }
                        })),
                )
                .child(dynamic(move || {
                    let peers = member_peers.get();
                    let chosen = selected_peers.get();
                    if peers.is_empty() {
                        return text("当前网络暂无其他成员设备。")
                            .text_size(px(12.0))
                            .text_color(p.text_3)
                            .into_element();
                    }
                    peers
                        .into_iter()
                        .fold(
                            view().flex_row().flex_wrap().gap(px(6.0)),
                            |row, (id, label)| {
                                let sel = chosen.contains(&id);
                                row.child(dev_chip_btn(label, sel, false, p, move || {
                                    selected_peers.update(|set| {
                                        if !set.remove(&id) {
                                            set.insert(id);
                                        }
                                    });
                                    error.set(None);
                                }))
                            },
                        )
                        .into_element()
                })),
        )
        .child(dynamic(move || {
            let (proto, master_on, missing_count) = acl_gap_info.get();
            let proto_name = match proto {
                ForwardProtocol::Tcp => "TCP",
                ForwardProtocol::Udp => "UDP",
            };
            if !master_on || missing_count > 0 {
                apple_group_card(p)
                    .child(
                        apple_list_row(p, false)
                            .child(
                                text(format!(
                                    "同步开启本机 {proto_name} 转发总开关并放行所选设备"
                                ))
                                .flex_1()
                                .min_w(px(0.0))
                                .text_size(px(12.0))
                                .text_color(p.text_1),
                            )
                            .child(dev_switch(
                                "同步补齐本机端口转发权限",
                                move || sync_acl.get(),
                                false,
                                skin,
                                p,
                                move |next| sync_acl.set(next),
                            )),
                    )
                    .into_element()
            } else {
                inline_note(
                    format!("本机 {proto_name} 转发权限已就绪，保存后立即生效。"),
                    Tone::Green,
                    p,
                )
                .into_element()
            }
        }))
        .child(dynamic(move || {
            error.get().map(|err| inline_note(err, Tone::Red, p))
        }))
        .into_element();

    let footer = view()
        .flex_row()
        .items_center()
        .justify_end()
        .gap(px(8.0))
        .child(action_button(
            "取消",
            ButtonVariant::Secondary,
            true,
            move || ui.close_overlay(),
            p,
        ))
        .child(
            action_button(
                "保存白名单规则",
                ButtonVariant::Primary,
                true,
                move || submit_btn(),
                p,
            )
            .disabled(move || selected_peers.with(BTreeSet::is_empty)),
        )
        .into_element();

    skin_modal_shell(
        skin,
        "本机开放端口（白名单）",
        468.0,
        body,
        footer,
        move || ui.close_overlay(),
        p,
    )
}

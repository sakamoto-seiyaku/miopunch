//! Android 16 Material 3 Expressive Dev lens (Mobile 4-Layer Architecture):
//! - M1: On-demand status pills (paused / relay / local serve / guest links; collapses to
//!   zero mounted height & zero gap when healthy, since `shell_android_v4::top_app_bar`
//!   already renders the `"开发"` title and global status pill).
//! - M2: `快速内网服务` hero — integrated jump-node Omnibar (`经由 [节点 ▾]` + URL input +
//!   `>= 48dp` Go button dispatching `Action::OpenWebProxy` and auto-opening `last_web_proxy`
//!   in the system browser) + single-column 2dp-gap M3 Expressive bookmark group (`44x44`
//!   `host_tone_for_key` monogram badge, offline muted badge, `>= 48dp` `UiIcon::MoreV`, zero
//!   list chevrons, zero star icons).
//! - M3: `开发节点` — independent full-width telemetry card group (zero global peer selection
//!   linkage), clickable path/relay badge -> `ui.open_diag(Some(id))`, `tabular_nums` session
//!   count, tapping opens Node Detail M3 BottomSheet (read-only live sessions + copy
//!   `miocube ssh <peer> --workspace <ws>`, quick jump-via-peer, network diagnostics).
//! - M4: Bottom collapsible `离线或未开放开发服务 (N)` bar.
//!
//! Strictly excludes desktop port-forward tables, local tmux spawn/attach controls, and
//! cross-panel global selection linkage.

use std::rc::Rc;

use miocube_types::{
    NodeId,
    host_ipc::{AclService, GuestSummary},
};
use nsh_base::{button, input};
use nsh_core::{
    Color,
    element::{AnyElement, dynamic, set_clipboard_text, when},
    prelude::*,
};

use crate::{
    DevDrawer, Overlay, Route, SettingsSheetPage, Ui, android_bridge,
    diag_slots::{PeerHealthTone, peer_health_badge},
    node::{Action, Device, Snapshot, TerminalPeerWorkspaces},
    settings_sheet_v4::style_input,
    shell_android_v4::m3_expressive_card,
    terminal_launch::{self, LaunchOutcome},
    theme_v4::host_tone_for_key,
    ui_icons::{UiIcon, icon_view},
    ui_kit::{Tone, UiPalette, badge, m3_bottom_sheet},
    ui_preferences::DevWebBookmark,
};

#[derive(Clone, PartialEq)]
struct AndroidDevPeer {
    id: String,
    name: String,
    online: bool,
    is_relay: bool,
    path_label: String,
    web_capable: bool,
    term_capable: bool,
    workspaces: TerminalPeerWorkspaces,
}

impl AndroidDevPeer {
    fn is_available(&self) -> bool {
        self.online && (self.web_capable || self.term_capable)
    }

    fn unavailable_reason(&self) -> &'static str {
        if !self.online {
            "离线"
        } else {
            "未开放开发服务"
        }
    }
}

fn peer_display_name(device: &Device) -> String {
    device
        .display_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| crate::short_id(&device.id).to_owned())
}

fn remote_service_capable(snapshot: &Snapshot, device: &Device, service: AclService) -> bool {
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

fn collect_dev_peers(ui: Ui) -> Vec<AndroidDevPeer> {
    let raw = ui.state.with(|s| {
        s.devices
            .iter()
            .filter(|d| !d.own)
            .map(|dev| {
                let web_capable = remote_service_capable(s, dev, AclService::Web);
                let term_capable = remote_service_capable(s, dev, AclService::Terminal);
                let workspaces = s
                    .terminal_workspaces
                    .get(&dev.id)
                    .cloned()
                    .unwrap_or_default();
                (
                    dev.id.clone(),
                    peer_display_name(dev),
                    web_capable,
                    term_capable,
                    workspaces,
                )
            })
            .collect::<Vec<_>>()
    });

    raw.into_iter()
        .map(|(id, name, web_capable, term_capable, workspaces)| {
            let health = peer_health_badge(ui, &id);
            let route = ui.snapshot_peer_route_label(&id);
            let online = health.tone != PeerHealthTone::Offline;
            let is_relay = online
                && (health.tone == PeerHealthTone::SlowRelay
                    || health.label.contains("中继")
                    || health.label.contains("中转")
                    || route
                        .as_deref()
                        .is_some_and(|r| r.contains("中继") || r.contains("中转")));
            let path_label = route
                .filter(|r| !r.trim().is_empty() && r != "链路状态未报告" && r != "未选中路径")
                .unwrap_or_else(|| {
                    if !online {
                        "离线".to_owned()
                    } else if !health.label.trim().is_empty() {
                        health.label
                    } else {
                        "直连".to_owned()
                    }
                });
            AndroidDevPeer {
                id,
                name,
                online,
                is_relay,
                path_label,
                web_capable,
                term_capable,
                workspaces,
            }
        })
        .collect()
}

fn normalize_web_url(raw: &str) -> Result<String, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("请输入端口（如 :3000）或 http(s):// 地址");
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("地址中不能包含空白或控制字符");
    }
    if let Some(rest) = trimmed.strip_prefix(':') {
        let port_str = rest.split(['/', '?', '#']).next().unwrap_or("");
        if port_str.parse::<u16>().is_ok() {
            return Ok(format!("http://127.0.0.1:{rest}"));
        }
        return Err("端口格式无效，例如 :3000 或 :8080/ui");
    }
    if trimmed.parse::<u16>().is_ok() {
        return Ok(format!("http://127.0.0.1:{trimmed}"));
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        let after_scheme = trimmed
            .strip_prefix("http://")
            .or_else(|| trimmed.strip_prefix("https://"))
            .unwrap_or("");
        if after_scheme.is_empty() {
            return Err("请输入完整的内网服务主机地址");
        }
        return Ok(trimmed.to_owned());
    }
    if trimmed.contains("://") {
        return Err("仅支持 http:// 或 https:// 内网服务地址");
    }
    Ok(format!("http://{trimmed}"))
}

fn short_web_host_display(raw: &str) -> String {
    let stripped = raw
        .trim()
        .strip_prefix("https://")
        .or_else(|| raw.trim().strip_prefix("http://"))
        .unwrap_or_else(|| raw.trim());
    if let Some(port) = stripped
        .strip_prefix("127.0.0.1:")
        .or_else(|| stripped.strip_prefix("localhost:"))
    {
        format!(":{port}")
    } else {
        stripped.trim_end_matches('/').to_owned()
    }
}

fn badge_monogram(title: &str, url: &str) -> String {
    let from_title = title.trim().chars().find(|c| !c.is_whitespace());
    if let Some(ch) = from_title {
        return ch.to_uppercase().collect();
    }
    let display = short_web_host_display(url);
    display
        .chars()
        .find(|c| c.is_alphanumeric())
        .map(|c| c.to_uppercase().collect())
        .unwrap_or_else(|| "W".to_owned())
}

fn next_bookmark_id(existing: &[DevWebBookmark]) -> String {
    let mut seq = existing.len() + 1;
    loop {
        let cand = format!("bm-{seq}");
        if !existing.iter().any(|b| b.id == cand) {
            return cand;
        }
        seq += 1;
    }
}

fn guest_service_label(service: AclService) -> &'static str {
    match service {
        AclService::TcpForward => "TCP 端口",
        AclService::UdpForward => "UDP 端口",
        AclService::Terminal => "远程终端",
        AclService::Web => "内网 Web",
        other => crate::daily_card_label(other),
    }
}

fn m3_tonal_btn(
    label: impl Into<SharedString>,
    accent: bool,
    disabled: bool,
    on_press: impl Fn() + 'static,
    p: UiPalette,
) -> AnyElement {
    let label: SharedString = label.into();
    button()
        .accessibility_label(Some(label.clone()))
        .disabled(disabled)
        .disabled_style(|s| s.opacity(0.42))
        .flex_shrink_0()
        .min_h(px(48.0))
        .min_w(px(48.0))
        .px(px(16.0))
        .rounded_full()
        .bg(if accent {
            p.primary_container
        } else {
            p.bg_subtle
        })
        .hover(move |s| s.bg(p.bg_hover))
        .active(|s| s.opacity(0.84))
        .items_center()
        .justify_center()
        .on_press(on_press)
        .child(
            text(label)
                .text_size(px(13.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(if accent {
                    p.on_primary_container
                } else {
                    p.text_1
                }),
        )
        .into_element()
}

fn m3_filled_btn(
    label: impl Into<SharedString>,
    disabled: bool,
    on_press: impl Fn() + 'static,
    p: UiPalette,
) -> AnyElement {
    let label: SharedString = label.into();
    button()
        .accessibility_label(Some(label.clone()))
        .disabled(disabled)
        .disabled_style(|s| s.opacity(0.42))
        .flex_shrink_0()
        .min_h(px(48.0))
        .min_w(px(48.0))
        .px(px(18.0))
        .rounded_full()
        .bg(p.accent)
        .hover(move |s| s.bg(p.accent_hover))
        .active(|s| s.opacity(0.86))
        .items_center()
        .justify_center()
        .on_press(on_press)
        .child(
            text(label)
                .text_size(px(13.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.on_accent),
        )
        .into_element()
}

fn m3_danger_btn(
    label: impl Into<SharedString>,
    on_press: impl Fn() + 'static,
    p: UiPalette,
) -> AnyElement {
    let label: SharedString = label.into();
    button()
        .accessibility_label(Some(label.clone()))
        .flex_shrink_0()
        .min_h(px(48.0))
        .min_w(px(48.0))
        .px(px(16.0))
        .rounded_full()
        .bg(p.red_soft)
        .border_1()
        .border_color(p.red_border)
        .hover(move |s| s.bg(p.red_hover))
        .active(|s| s.opacity(0.84))
        .items_center()
        .justify_center()
        .on_press(on_press)
        .child(
            text(label)
                .text_size(px(13.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.red_ink),
        )
        .into_element()
}

/// Entry point for Android 16 Material 3 Expressive Dev lens (Mobile 4-Layer).
pub(crate) fn render(ui: Ui) -> AnyElement {
    let p = ui.palette();
    let via_peer_id: Signal<Option<String>> = signal(None);
    let omni_url = signal(String::new());
    let via_picker_open = signal(false);
    let offline_expanded = signal(false);

    // Track `Snapshot.last_web_proxy` changes and auto-launch the temporary loopback proxy
    // URL in the system browser (skipping any pre-existing value from before mount).
    let initial_proxy_id = ui
        .state
        .with_untracked(|s| s.last_web_proxy.as_ref().map(|p| p.id.clone()));
    let last_opened_proxy_id: Signal<Option<String>> = signal(initial_proxy_id);
    effect(move || {
        let proxy = ui.state.with(|s| s.last_web_proxy.clone());
        if let Some(proxy) = proxy
            && last_opened_proxy_id.get_untracked().as_deref() != Some(proxy.id.as_str())
        {
            last_opened_proxy_id.set(Some(proxy.id.clone()));
            if android_bridge::open_browser_url(&proxy.local_url) {
                ui.show_toast(format!("已在系统浏览器打开 {}", proxy.origin));
            } else {
                match terminal_launch::open_http_url_or_copy(&proxy.local_url) {
                    LaunchOutcome::Launched(_) => {
                        ui.show_toast(format!("已在浏览器打开 {}", proxy.origin));
                    }
                    LaunchOutcome::Copied(_) => {
                        ui.show_toast(format!("已复制代理链接：{}", proxy.local_url));
                    }
                    LaunchOutcome::Failed(err) => {
                        ui.show_toast(err);
                    }
                }
            }
        }
    });

    let all_peers = computed(move || collect_dev_peers(ui));
    let online_peers = computed(move || {
        all_peers.with(|list| {
            list.iter()
                .filter(|peer| peer.is_available())
                .cloned()
                .collect::<Vec<_>>()
        })
    });
    let web_peers = computed(move || {
        online_peers.with(|list| {
            list.iter()
                .filter(|peer| peer.web_capable)
                .cloned()
                .collect::<Vec<_>>()
        })
    });
    let relay_peers = computed(move || {
        online_peers.with(|list| {
            list.iter()
                .filter(|peer| peer.is_relay)
                .cloned()
                .collect::<Vec<_>>()
        })
    });
    let unavailable_peers = computed(move || {
        all_peers.with(|list| {
            list.iter()
                .filter(|peer| !peer.is_available())
                .cloned()
                .collect::<Vec<_>>()
        })
    });
    let active_guests = computed(move || {
        ui.state.with(|s| {
            s.host_features
                .as_ref()
                .and_then(|f| f.guests.as_deref())
                .unwrap_or(&[])
                .iter()
                .filter(|g| g.active && !g.ended)
                .cloned()
                .collect::<Vec<GuestSummary>>()
        })
    });
    let paused = computed(move || ui.state.with(|s| s.network_paused));
    let active_serves = computed(move || {
        ui.state.with(|s| {
            s.host_features
                .as_ref()
                .and_then(|f| f.serve_rules.as_ref())
                .map(Vec::len)
                .unwrap_or(0)
        })
    });

    // Keep `via_peer_id` pointed at a valid online web-capable peer when available.
    let active_via_peer = computed(move || {
        let candidates = web_peers.get();
        if candidates.is_empty() {
            return None;
        }
        if let Some(sel) = via_peer_id.get()
            && let Some(found) = candidates.iter().find(|peer| peer.id == sel)
        {
            return Some(found.clone());
        }
        candidates.into_iter().next()
    });

    let launch_omnibar: Rc<dyn Fn()> = Rc::new(move || {
        let Some(target_peer) = active_via_peer.get_untracked() else {
            ui.show_toast("当前没有可用的在线开发节点".into());
            return;
        };
        let raw = omni_url.get_untracked();
        match normalize_web_url(&raw) {
            Ok(url) => {
                ui.send(Action::OpenWebProxy {
                    peer: target_peer.id,
                    url,
                });
                ui.show_toast(format!("正在通过 {} 打开内网服务…", target_peer.name));
            }
            Err(msg) => ui.show_toast(msg.to_owned()),
        }
    });

    // =========================================================================
    // M1: On-Demand Status Pills (zero mounted height / gap when empty;
    //     `shell_android_v4::top_app_bar` already renders the `"开发"` title)
    // =========================================================================
    let m1_status_pills = dynamic(move || {
        let is_paused = paused.get();
        let relays = relay_peers.get();
        let serve_count = active_serves.get();
        let guests = active_guests.get();
        if !is_paused && relays.is_empty() && serve_count == 0 && guests.is_empty() {
            return None;
        }
        let mut row = view().flex_row().flex_wrap().items_center().gap(px(8.0));
        if is_paused {
            row = row.child(
                button()
                    .accessibility_label(Some(SharedString::from("查看已暂停网络状态")))
                    .min_h(px(48.0))
                    .min_w(px(48.0))
                    .px(px(14.0))
                    .rounded_full()
                    .bg(p.amber_soft)
                    .border_1()
                    .border_color(p.amber_border)
                    .active(|s| s.opacity(0.84))
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .on_press(move || ui.overlay.set(Some(Overlay::StatusPopover)))
                    .child(icon_view(UiIcon::Warning, 15.0, p.amber_ink))
                    .child(
                        text("网络已暂停")
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.amber_ink),
                    ),
            );
        }
        if let Some(first_relay) = relays.first() {
            let label = if relays.len() == 1 {
                format!("{} · {}", first_relay.name, first_relay.path_label)
            } else {
                format!("{} 台节点经中继", relays.len())
            };
            row = row.child(
                button()
                    .accessibility_label(Some(SharedString::from("查看中继连接诊断")))
                    .min_h(px(48.0))
                    .min_w(px(48.0))
                    .px(px(14.0))
                    .rounded_full()
                    .bg(p.amber_soft)
                    .border_1()
                    .border_color(p.amber_border)
                    .active(|s| s.opacity(0.84))
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .on_press(move || ui.open_diag(None))
                    .child(icon_view(UiIcon::Warning, 15.0, p.amber_ink))
                    .child(
                        text(label)
                            .tabular_nums()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.amber_ink),
                    ),
            );
        }
        if serve_count > 0 {
            let s_label = format!("本机开放 · {serve_count}");
            row = row.child(
                button()
                    .accessibility_label(Some(SharedString::from("管理本机开放服务")))
                    .min_h(px(48.0))
                    .min_w(px(48.0))
                    .px(px(14.0))
                    .rounded_full()
                    .bg(p.bg_subtle)
                    .border_1()
                    .border_color(p.border)
                    .active(|s| s.opacity(0.84))
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .on_press(move || {
                        ui.navigate(Route::SettingsPage(SettingsSheetPage::LocalServices));
                    })
                    .child(icon_view(UiIcon::Globe, 15.0, p.text_1))
                    .child(
                        text(s_label)
                            .tabular_nums()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text_1),
                    ),
            );
        }
        if !guests.is_empty() {
            let g_label = format!("访客链接 · {}", guests.len());
            row = row.child(
                button()
                    .accessibility_label(Some(SharedString::from("查看活跃访客链接")))
                    .min_h(px(48.0))
                    .min_w(px(48.0))
                    .px(px(14.0))
                    .rounded_full()
                    .bg(p.primary_container)
                    .active(|s| s.opacity(0.84))
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .on_press(move || ui.dev_drawer.set(Some(DevDrawer::LocalGuests)))
                    .child(icon_view(UiIcon::Link, 15.0, p.on_primary_container))
                    .child(
                        text(g_label)
                            .tabular_nums()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.on_primary_container),
                    ),
            );
        }
        Some(row)
    });

    // =========================================================================
    // M2: `快速内网服务` (Integrated Jump-Node Omnibar + 2dp Bookmark Group)
    // =========================================================================
    let launch_enter = launch_omnibar.clone();
    let launch_click = launch_omnibar;
    let m2_omnibar = view()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .p(px(6.0))
        .rounded(px(22.0))
        .bg(p.bg_card)
        .border_1()
        .border_color(p.border)
        .child(dynamic(move || {
            let via_label = active_via_peer
                .get()
                .map(|peer| peer.name)
                .unwrap_or_else(|| "无节点".to_owned());
            let has_peers = !web_peers.with(Vec::is_empty);
            button()
                .accessibility_label(Some(SharedString::from("选择跳转节点")))
                .disabled(!has_peers)
                .disabled_style(|s| s.opacity(0.45))
                .flex_shrink_0()
                .min_h(px(48.0))
                .min_w(px(48.0))
                .max_w(px(148.0))
                .px(px(12.0))
                .rounded(px(16.0))
                .bg(p.bg_subtle)
                .hover(move |s| s.bg(p.bg_hover))
                .active(|s| s.opacity(0.84))
                .flex_row()
                .items_center()
                .gap(px(5.0))
                .on_press(move || via_picker_open.set(true))
                .child(
                    text("经由")
                        .text_size(px(11.5))
                        .text_color(p.text_3)
                        .flex_shrink_0(),
                )
                .child(
                    text(via_label)
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_1)
                        .truncate()
                        .flex_1()
                        .min_w(px(0.0)),
                )
                .child(icon_view(UiIcon::ChevronDown, 13.0, p.text_2))
        }))
        .child(
            view().flex_1().min_w(px(0.0)).child(
                style_input(input(), p)
                    .h(px(48.0))
                    .rounded(px(14.0))
                    .label("内网服务地址")
                    .placeholder(":3000 或 http(s)://...")
                    .value(move || omni_url.get())
                    .on_change(move |value: &str| omni_url.set(value.to_owned()))
                    .on_submit(move |_: &str| launch_enter()),
            ),
        )
        .child(dynamic(move || {
            let can_go = active_via_peer.with(Option::is_some);
            let click_fn = launch_click.clone();
            button()
                .accessibility_label(Some(SharedString::from("前往内网服务")))
                .disabled(!can_go)
                .disabled_style(|s| s.opacity(0.42))
                .size(px(48.0))
                .flex_shrink_0()
                .rounded_full()
                .bg(if can_go { p.accent } else { p.bg_subtle })
                .hover(move |s| s.bg(p.accent_hover))
                .active(|s| s.opacity(0.85))
                .items_center()
                .justify_center()
                .on_press(move || click_fn())
                .child(icon_view(
                    UiIcon::Globe,
                    19.0,
                    if can_go { p.on_accent } else { p.text_3 },
                ))
        }));

    let m2_bookmarks_list = dynamic(move || {
        let bookmarks = ui.dev_web_bookmarks.get();
        let peers = all_peers.get();
        if bookmarks.is_empty() {
            return m3_expressive_card(0, 1, p)
                .child(
                    view()
                        .flex_col()
                        .items_center()
                        .gap(px(8.0))
                        .px(px(18.0))
                        .py(px(20.0))
                        .child(
                            text("尚未收藏常用内网服务")
                                .text_size(px(14.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_1),
                        )
                        .child(
                            text("在上方输入端口即可临时通过本机安全代理在浏览器打开，或添加常用服务书签一键直达。")
                                .text_size(px(12.5))
                                .text_color(p.text_2)
                                .text_center(),
                        )
                        .child(m3_tonal_btn(
                            "+ 添加书签",
                            true,
                            peers.is_empty(),
                            move || ui.dev_drawer.set(Some(DevDrawer::EditBookmark(None))),
                            p,
                        )),
                )
                .into_element();
        }

        let total = bookmarks.len();
        let mut group = view().flex_col().gap(px(2.0));
        for (idx, bm) in bookmarks.into_iter().enumerate() {
            let peer_opt = peers.iter().find(|item| item.id == bm.peer);
            let peer_name = peer_opt
                .map(|item| item.name.clone())
                .unwrap_or_else(|| crate::short_id(&bm.peer).to_owned());
            let is_offline = peer_opt.is_none_or(|item| !item.online);
            let no_web = !is_offline && peer_opt.is_some_and(|item| !item.web_capable);
            let unavailable = is_offline || no_web;

            let tone = host_tone_for_key(&p, &bm.peer);
            let monogram = badge_monogram(&bm.title, &bm.url);
            let display_title = if bm.title.trim().is_empty() {
                short_web_host_display(&bm.url)
            } else {
                bm.title.clone()
            };
            let host_short = short_web_host_display(&bm.url);
            let subtitle_text = if is_offline {
                format!("{peer_name} · {host_short}")
            } else if no_web {
                format!("{peer_name} · 未开放 Web")
            } else {
                format!("{peer_name} · {host_short}")
            };

            let open_peer = bm.peer.clone();
            let open_peer_name = peer_name.clone();
            let open_url = bm.url.clone();
            let edit_id = bm.id.clone();
            let edit_a11y = format!("编辑书签 {display_title}");

            group = group.child(
                m3_expressive_card(idx, total, p)
                    .opacity(if unavailable { 0.62_f32 } else { 1.0_f32 })
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .min_h(px(72.0))
                            .pr(px(6.0))
                            .gap(px(4.0))
                            .child(
                                button()
                                    .accessibility_label(Some(SharedString::from(format!(
                                        "打开 {display_title}"
                                    ))))
                                    .flex_row()
                                    .items_center()
                                    .gap(px(12.0))
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .min_h(px(72.0))
                                    .pl(px(14.0))
                                    .pr(px(6.0))
                                    .py(px(10.0))
                                    .bg(Color::TRANSPARENT)
                                    .hover(move |s| s.bg(p.bg_hover))
                                    .active(|s| s.opacity(0.84))
                                    .on_press(move || {
                                        if unavailable {
                                            ui.show_toast(format!(
                                                "{open_peer_name} 当前离线或未开放 Web 服务"
                                            ));
                                            return;
                                        }
                                        match normalize_web_url(&open_url) {
                                            Ok(url) => {
                                                ui.send(Action::OpenWebProxy {
                                                    peer: open_peer.clone(),
                                                    url,
                                                });
                                                ui.show_toast(format!(
                                                    "正在通过 {open_peer_name} 打开内网服务…"
                                                ));
                                            }
                                            Err(err) => ui.show_toast(err.to_owned()),
                                        }
                                    })
                                    .child(
                                        view()
                                            .size(px(44.0))
                                            .flex_shrink_0()
                                            .rounded(px(14.0))
                                            .bg(tone.bg)
                                            .border_1()
                                            .border_color(tone.border)
                                            .items_center()
                                            .justify_center()
                                            .child(
                                                text(monogram)
                                                    .text_size(px(16.0))
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(tone.fg),
                                            ),
                                    )
                                    .child(
                                        view()
                                            .flex_col()
                                            .flex_1()
                                            .min_w(px(0.0))
                                            .gap(px(3.0))
                                            .child(
                                                view()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap(px(6.0))
                                                    .min_w(px(0.0))
                                                    .child(
                                                        text(display_title)
                                                            .text_size(px(15.0))
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .text_color(p.text_1)
                                                            .truncate(),
                                                    )
                                                    .child(is_offline.then(|| {
                                                        badge("离线", Tone::Neutral, p)
                                                    }))
                                                    .child(no_web.then(|| {
                                                        badge("未开放", Tone::Neutral, p)
                                                    })),
                                            )
                                            .child(
                                                text(subtitle_text)
                                                    .tabular_nums()
                                                    .text_size(px(12.5))
                                                    .text_color(p.text_2)
                                                    .truncate(),
                                            ),
                                    ),
                            )
                            .child(
                                button()
                                    .accessibility_label(Some(SharedString::from(edit_a11y)))
                                    .size(px(48.0))
                                    .flex_shrink_0()
                                    .rounded_full()
                                    .bg(Color::TRANSPARENT)
                                    .hover(move |s| s.bg(p.bg_hover))
                                    .active(|s| s.opacity(0.84))
                                    .items_center()
                                    .justify_center()
                                    .on_press(move || {
                                        ui.dev_drawer
                                            .set(Some(DevDrawer::EditBookmark(Some(edit_id.clone()))));
                                    })
                                    .child(icon_view(UiIcon::MoreV, 18.0, p.text_2)),
                            ),
                    ),
            );
        }
        group.into_element()
    });

    let m2_section = view()
        .flex_col()
        .gap(px(10.0))
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .px(px(4.0))
                .child(
                    text("快速内网服务")
                        .text_size(px(13.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.accent),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(dynamic(move || {
                            let count = ui.dev_web_bookmarks.with(Vec::len);
                            (count > 0).then(|| {
                                text(format!("{count} 项"))
                                    .tabular_nums()
                                    .text_size(px(12.0))
                                    .text_color(p.text_2)
                            })
                        }))
                        .child(dynamic(move || {
                            let has_any_peer = !all_peers.with(Vec::is_empty);
                            m3_tonal_btn(
                                "+ 添加书签",
                                true,
                                !has_any_peer,
                                move || ui.dev_drawer.set(Some(DevDrawer::EditBookmark(None))),
                                p,
                            )
                        })),
                ),
        )
        .child(m2_omnibar)
        .child(m2_bookmarks_list);

    // =========================================================================
    // M3: `开发节点` (Independent Full-Width Telemetry Cards, Zero Linkage)
    // =========================================================================
    let m3_section = view()
        .flex_col()
        .gap(px(10.0))
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .px(px(4.0))
                .child(
                    text("开发节点")
                        .text_size(px(13.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.accent),
                )
                .child(
                    text(move || format!("{} 台在线", online_peers.with(Vec::len)))
                        .tabular_nums()
                        .text_size(px(12.0))
                        .text_color(p.text_2),
                ),
        )
        .child(dynamic(move || {
            let peers = online_peers.get();
            if peers.is_empty() {
                return m3_expressive_card(0, 1, p)
                    .child(
                        view().px(px(16.0)).py(px(18.0)).child(
                            text("当前没有在线的远程开发节点。其他成员设备上线并开放开发服务后将自动显示在此。")
                                .text_size(px(13.0))
                                .text_color(p.text_2),
                        ),
                    )
                    .into_element();
            }

            let total = peers.len();
            let mut group = view().flex_col().gap(px(2.0));
            for (idx, peer) in peers.into_iter().enumerate() {
                let peer_id_detail = peer.id.clone();
                let peer_id_diag = peer.id.clone();
                let peer_name = peer.name.clone();
                let session_count = peer.workspaces.workspaces.len();
                let session_text = if peer.workspaces.loading {
                    "同步会话中…".to_owned()
                } else if session_count > 0 {
                    format!("{session_count} 个活跃会话")
                } else if peer.term_capable && peer.web_capable {
                    "终端 · 内网服务就绪".to_owned()
                } else if peer.web_capable {
                    "内网服务就绪".to_owned()
                } else {
                    "远程终端就绪".to_owned()
                };
                let badge_label = if peer.is_relay {
                    peer.path_label.clone()
                } else if peer.path_label.is_empty() {
                    "直连".to_owned()
                } else {
                    peer.path_label.clone()
                };
                let is_relay = peer.is_relay;

                group = group.child(
                    m3_expressive_card(idx, total, p).child(
                        view()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .min_h(px(72.0))
                            .pr(px(8.0))
                            .gap(px(6.0))
                            .child(
                                button()
                                    .accessibility_label(Some(SharedString::from(format!(
                                        "查看开发节点 {peer_name} 详情"
                                    ))))
                                    .flex_row()
                                    .items_center()
                                    .gap(px(12.0))
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .min_h(px(72.0))
                                    .pl(px(16.0))
                                    .pr(px(6.0))
                                    .py(px(10.0))
                                    .bg(Color::TRANSPARENT)
                                    .hover(move |s| s.bg(p.bg_hover))
                                    .active(|s| s.opacity(0.84))
                                    .on_press(move || {
                                        ui.dev_drawer
                                            .set(Some(DevDrawer::Peer(peer_id_detail.clone())));
                                        ui.send(Action::ListTerminalWorkspaces {
                                            peer: peer_id_detail.clone(),
                                        });
                                    })
                                    .child(
                                        view()
                                            .size(px(9.0))
                                            .flex_shrink_0()
                                            .rounded_full()
                                            .bg(if is_relay { p.amber } else { p.green }),
                                    )
                                    .child(
                                        view()
                                            .flex_col()
                                            .flex_1()
                                            .min_w(px(0.0))
                                            .gap(px(3.0))
                                            .child(
                                                text(peer_name)
                                                    .text_size(px(15.0))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(p.text_1)
                                                    .truncate(),
                                            )
                                            .child(
                                                text(session_text)
                                                    .tabular_nums()
                                                    .text_size(px(12.5))
                                                    .text_color(p.text_2)
                                                    .truncate(),
                                            ),
                                    ),
                            )
                            .child(
                                button()
                                    .accessibility_label(Some(SharedString::from("查看此节点连接诊断")))
                                    .min_h(px(48.0))
                                    .min_w(px(48.0))
                                    .px(px(6.0))
                                    .flex_shrink_0()
                                    .rounded_full()
                                    .bg(Color::TRANSPARENT)
                                    .active(|s| s.opacity(0.84))
                                    .items_center()
                                    .justify_center()
                                    .on_press(move || ui.open_diag(Some(peer_id_diag.clone())))
                                    .child(
                                        view()
                                            .px(px(10.0))
                                            .py(px(5.0))
                                            .rounded_full()
                                            .bg(if is_relay {
                                                p.amber_soft
                                            } else {
                                                p.green_soft
                                            })
                                            .border_1()
                                            .border_color(if is_relay {
                                                p.amber_border
                                            } else {
                                                p.green_border
                                            })
                                            .child(
                                                text(badge_label)
                                                    .tabular_nums()
                                                    .text_size(px(11.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(if is_relay {
                                                        p.amber_ink
                                                    } else {
                                                        p.green_ink
                                                    }),
                                            ),
                                    ),
                            ),
                    ),
                );
            }
            group.into_element()
        }));

    // =========================================================================
    // M4: Bottom Collapsed Offline / Unavailable Bar
    // =========================================================================
    let m4_section = dynamic(move || {
        let unavail = unavailable_peers.get();
        if unavail.is_empty() {
            return None;
        }
        let open = offline_expanded.get();
        let total = if open { 1 + unavail.len() } else { 1 };
        let mut group = view().flex_col().gap(px(2.0));

        group = group.child(
            m3_expressive_card(0, total, p).child(
                button()
                    .accessibility_label(Some(SharedString::from("展开或收起离线或未开放开发服务节点")))
                    .w_full()
                    .min_h(px(56.0))
                    .px(px(16.0))
                    .py(px(10.0))
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .bg(Color::TRANSPARENT)
                    .hover(move |s| s.bg(p.bg_hover))
                    .active(|s| s.opacity(0.84))
                    .on_press(move || offline_expanded.set(!offline_expanded.get_untracked()))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap(px(9.0))
                            .child(view().size(px(8.0)).rounded_full().bg(p.dot_offline))
                            .child(
                                text(format!("离线或未开放开发服务 ({})", unavail.len()))
                                    .tabular_nums()
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_2),
                            ),
                    )
                    .child(icon_view(UiIcon::ChevronDown, 16.0, p.text_2)),
            ),
        );

        if open {
            for (offset, peer) in unavail.into_iter().enumerate() {
                let peer_id = peer.id.clone();
                let peer_name = peer.name.clone();
                let reason = peer.unavailable_reason();
                group = group.child(
                    m3_expressive_card(1 + offset, total, p).child(
                        button()
                            .accessibility_label(Some(SharedString::from(format!(
                                "查看节点 {peer_name} 状态"
                            ))))
                            .w_full()
                            .min_h(px(56.0))
                            .px(px(16.0))
                            .py(px(10.0))
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(10.0))
                            .bg(Color::TRANSPARENT)
                            .hover(move |s| s.bg(p.bg_hover))
                            .active(|s| s.opacity(0.84))
                            .on_press(move || {
                                ui.dev_drawer.set(Some(DevDrawer::Peer(peer_id.clone())));
                            })
                            .child(
                                view()
                                    .flex_col()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .gap(px(2.0))
                                    .child(
                                        text(peer_name)
                                            .text_size(px(14.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text_2)
                                            .truncate(),
                                    )
                                    .child(
                                        text(reason)
                                            .text_size(px(12.0))
                                            .text_color(p.text_3),
                                    ),
                            )
                            .child(badge("只读", Tone::Neutral, p)),
                    ),
                );
            }
        }

        Some(group)
    });

    // =========================================================================
    // M3 Bottom Sheets: Jump-Node Picker / Node Detail / Add-Edit Bookmark / Guests
    // =========================================================================
    let via_picker_sheet = when(
        move || via_picker_open.get(),
        move || render_via_picker_sheet(via_picker_open, via_peer_id, web_peers, active_via_peer, p),
    );

    let drawer_sheet = dynamic(move || match ui.dev_drawer.get() {
        Some(DevDrawer::Peer(peer_id)) => Some(render_peer_detail_sheet(
            ui,
            peer_id,
            all_peers,
            via_peer_id,
            p,
        )),
        Some(DevDrawer::EditBookmark(bookmark_id)) => Some(render_bookmark_editor_sheet(
            ui,
            bookmark_id,
            all_peers,
            active_via_peer,
            p,
        )),
        Some(DevDrawer::LocalGuests) => Some(render_guests_sheet(ui, active_guests, p)),
        _ => None,
    });

    view()
        .flex_col()
        .flex_1()
        .min_h(px(0.0))
        .w_full()
        .bg(p.bg_canvas)
        .child(
            scroll().flex_1().min_h(px(0.0)).w_full().child(
                view().w_full().items_center().child(
                    view()
                        .w_full()
                        .max_w(px(640.0))
                        .px(px(16.0))
                        .pt(px(4.0))
                        .pb(px(32.0))
                        .flex_col()
                        .gap(px(18.0))
                        .child(m1_status_pills)
                        .child(m2_section)
                        .child(m3_section)
                        .child(m4_section),
                ),
            ),
        )
        .child(via_picker_sheet)
        .child(drawer_sheet)
        .into_element()
}

fn render_via_picker_sheet(
    via_picker_open: Signal<bool>,
    via_peer_id: Signal<Option<String>>,
    web_peers: Memo<Vec<AndroidDevPeer>>,
    active_via_peer: Memo<Option<AndroidDevPeer>>,
    p: UiPalette,
) -> AnyElement {
    let body = dynamic(move || {
        let peers = web_peers.get();
        let current_id = active_via_peer.get().map(|item| item.id);
        if peers.is_empty() {
            return view()
                .py(px(12.0))
                .child(
                    text("当前暂无开放内网 Web 服务的在线节点。")
                        .text_size(px(13.5))
                        .text_color(p.text_2),
                )
                .into_element();
        }
        let total = peers.len();
        let mut group = view().flex_col().gap(px(2.0));
        for (idx, peer) in peers.into_iter().enumerate() {
            let selected = current_id.as_deref() == Some(peer.id.as_str());
            let tone = host_tone_for_key(&p, &peer.id);
            let monogram = badge_monogram(&peer.name, &peer.id);
            let choose_id = peer.id.clone();
            group = group.child(
                m3_expressive_card(idx, total, p).child(
                    button()
                        .accessibility_label(Some(SharedString::from(format!(
                            "选择 {} 作为跳转节点",
                            peer.name
                        ))))
                        .w_full()
                        .min_h(px(64.0))
                        .px(px(14.0))
                        .py(px(10.0))
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(12.0))
                        .bg(if selected {
                            p.primary_container
                        } else {
                            Color::TRANSPARENT
                        })
                        .on_press(move || {
                            via_peer_id.set(Some(choose_id.clone()));
                            via_picker_open.set(false);
                        })
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap(px(12.0))
                                .flex_1()
                                .min_w(px(0.0))
                                .child(
                                    view()
                                        .size(px(40.0))
                                        .flex_shrink_0()
                                        .rounded(px(13.0))
                                        .bg(tone.bg)
                                        .border_1()
                                        .border_color(tone.border)
                                        .items_center()
                                        .justify_center()
                                        .child(
                                            text(monogram)
                                                .text_size(px(15.0))
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(tone.fg),
                                        ),
                                )
                                .child(
                                    view()
                                        .flex_col()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .gap(px(2.0))
                                        .child(
                                            text(peer.name)
                                                .text_size(px(15.0))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(if selected {
                                                    p.on_primary_container
                                                } else {
                                                    p.text_1
                                                })
                                                .truncate(),
                                        )
                                        .child(
                                            text(peer.path_label)
                                                .tabular_nums()
                                                .text_size(px(12.0))
                                                .text_color(if selected {
                                                    p.on_primary_container
                                                } else {
                                                    p.text_2
                                                }),
                                        ),
                                ),
                        )
                        .child(selected.then(|| {
                            icon_view(UiIcon::Check, 18.0, p.on_primary_container)
                        })),
                ),
            );
        }
        group.into_element()
    })
    .into_element();

    m3_bottom_sheet(
        &p,
        Some("选择跳转节点".to_owned()),
        body,
        move || via_picker_open.set(false),
    )
}

fn render_peer_detail_sheet(
    ui: Ui,
    peer_id: String,
    all_peers: Memo<Vec<AndroidDevPeer>>,
    via_peer_id: Signal<Option<String>>,
    p: UiPalette,
) -> AnyElement {
    let close = move || ui.dev_drawer.set(None);
    let peer_id_lookup = peer_id.clone();
    let peer_memo = computed(move || {
        all_peers.with(|list| {
            list.iter()
                .find(|item| item.id == peer_id_lookup)
                .cloned()
        })
    });

    let title = peer_memo
        .get_untracked()
        .map(|item| item.name)
        .unwrap_or_else(|| crate::short_id(&peer_id).to_owned());

    let peer_id_refresh = peer_id.clone();
    let peer_id_via = peer_id.clone();
    let peer_id_diag = peer_id.clone();
    let peer_id_base_cmd = peer_id;

    let body = dynamic(move || {
        let peer_opt = peer_memo.get();
        let (peer_name, online, is_relay, path_label, web_capable, workspaces) = match peer_opt {
            Some(peer) => (
                peer.name,
                peer.online,
                peer.is_relay,
                peer.path_label,
                peer.web_capable,
                peer.workspaces,
            ),
            None => (
                crate::short_id(&peer_id_base_cmd).to_owned(),
                false,
                false,
                "离线".to_owned(),
                false,
                TerminalPeerWorkspaces::default(),
            ),
        };

        let via_name = peer_name.clone();
        let via_target = peer_id_via.clone();
        let diag_target = peer_id_diag.clone();
        let refresh_target = peer_id_refresh.clone();
        let ssh_target = peer_name.clone();
        let base_cmd = terminal_launch::ssh_command_string(&ssh_target, None);
        let base_cmd_copy = base_cmd.clone();

        let sessions_view: AnyElement = if workspaces.loading {
            m3_expressive_card(0, 1, p)
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .px(px(14.0))
                        .py(px(14.0))
                        .child(icon_view(UiIcon::Refresh, 15.0, p.accent))
                        .child(
                            text("正在同步远端终端会话列表…")
                                .text_size(px(13.0))
                                .text_color(p.text_2),
                        ),
                )
                .into_element()
        } else if let Some(err) = &workspaces.error {
            m3_expressive_card(0, 1, p)
                .child(
                    view().px(px(14.0)).py(px(12.0)).child(
                        text(format!(
                            "读取会话失败：{}",
                            crate::sanitize_diagnostic_text(err)
                        ))
                        .text_size(px(12.5))
                        .text_color(p.red_ink),
                    ),
                )
                .into_element()
        } else if workspaces.workspaces.is_empty() {
            m3_expressive_card(0, 1, p)
                .child(
                    view().px(px(14.0)).py(px(14.0)).child(
                        text("该节点当前无活跃终端会话（移动端仅只读查看并复制 SSH 命令）。")
                            .text_size(px(12.5))
                            .text_color(p.text_2),
                    ),
                )
                .into_element()
        } else {
            let total = workspaces.workspaces.len();
            let mut list = view().flex_col().gap(px(2.0));
            for (idx, ws) in workspaces.workspaces.iter().enumerate() {
                let cmd = terminal_launch::ssh_command_string(&ssh_target, Some(ws));
                let cmd_copy = cmd.clone();
                let copy_a11y = format!("复制会话 {ws} 连接命令");
                list = list.child(
                    m3_expressive_card(idx, total, p).child(
                        view()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .min_h(px(64.0))
                            .pl(px(14.0))
                            .pr(px(8.0))
                            .py(px(8.0))
                            .child(
                                view()
                                    .flex_col()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .gap(px(3.0))
                                    .child(
                                        text(ws.clone())
                                            .font_family("Consolas, monospace")
                                            .text_size(px(14.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.text_1)
                                            .truncate(),
                                    )
                                    .child(
                                        text(cmd)
                                            .font_family("Consolas, monospace")
                                            .text_size(px(11.5))
                                            .text_color(p.text_2)
                                            .truncate(),
                                    ),
                            )
                            .child(
                                button()
                                    .accessibility_label(Some(SharedString::from(copy_a11y)))
                                    .size(px(48.0))
                                    .flex_shrink_0()
                                    .rounded_full()
                                    .bg(p.bg_subtle)
                                    .hover(move |s| s.bg(p.bg_hover))
                                    .active(|s| s.opacity(0.84))
                                    .items_center()
                                    .justify_center()
                                    .on_press(move || {
                                        let _ = set_clipboard_text(cmd_copy.clone());
                                        ui.show_toast(format!("已复制命令：{cmd_copy}"));
                                    })
                                    .child(icon_view(UiIcon::Copy, 18.0, p.accent_ink)),
                            ),
                    ),
                );
            }
            list.into_element()
        };

        view()
            .flex_col()
            .gap(px(14.0))
            .child(
                view()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.0))
                    .child(badge(
                        if !online {
                            "离线"
                        } else if is_relay {
                            "经中继"
                        } else {
                            "在线"
                        },
                        if !online {
                            Tone::Neutral
                        } else if is_relay {
                            Tone::Amber
                        } else {
                            Tone::Green
                        },
                        p,
                    ))
                    .child(
                        text(path_label)
                            .tabular_nums()
                            .text_size(px(12.5))
                            .text_color(p.text_2),
                    ),
            )
            .child(
                view()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.0))
                    .child(m3_filled_btn(
                        "经由此节点访问内网",
                        !(online && web_capable),
                        move || {
                            via_peer_id.set(Some(via_target.clone()));
                            ui.dev_drawer.set(None);
                            ui.show_toast(format!(
                                "已切换跳转节点为 {via_name}，可在顶部直接输入端口或网址"
                            ));
                        },
                        p,
                    ))
                    .child(m3_tonal_btn(
                        "网络诊断与连接详情",
                        true,
                        false,
                        move || {
                            ui.dev_drawer.set(None);
                            ui.open_diag(Some(diag_target.clone()));
                        },
                        p,
                    )),
            )
            .child(
                view()
                    .flex_col()
                    .gap(px(8.0))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(
                                text("远程终端会话（只读）")
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.accent),
                            )
                            .child(m3_tonal_btn(
                                "刷新",
                                false,
                                !online,
                                move || {
                                    ui.send(Action::ListTerminalWorkspaces {
                                        peer: refresh_target.clone(),
                                    });
                                },
                                p,
                            )),
                    )
                    .child(sessions_view)
                    .child(
                        m3_expressive_card(0, 1, p).child(
                            view()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(8.0))
                                .min_h(px(58.0))
                                .pl(px(14.0))
                                .pr(px(8.0))
                                .py(px(8.0))
                                .child(
                                    view()
                                        .flex_col()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .gap(px(2.0))
                                        .child(
                                            text("默认 SSH 命令")
                                                .text_size(px(12.0))
                                                .text_color(p.text_3),
                                        )
                                        .child(
                                            text(base_cmd)
                                                .font_family("Consolas, monospace")
                                                .text_size(px(12.0))
                                                .text_color(p.text_1)
                                                .truncate(),
                                        ),
                                )
                                .child(
                                    button()
                                        .accessibility_label(Some(SharedString::from("复制默认 SSH 命令")))
                                        .size(px(48.0))
                                        .flex_shrink_0()
                                        .rounded_full()
                                        .bg(p.bg_subtle)
                                        .hover(move |s| s.bg(p.bg_hover))
                                        .active(|s| s.opacity(0.84))
                                        .items_center()
                                        .justify_center()
                                        .on_press(move || {
                                            let _ = set_clipboard_text(base_cmd_copy.clone());
                                            ui.show_toast(format!("已复制命令：{base_cmd_copy}"));
                                        })
                                        .child(icon_view(UiIcon::Copy, 18.0, p.accent_ink)),
                                ),
                        ),
                    ),
            )
    })
    .into_element();

    m3_bottom_sheet(&p, Some(title), body, close)
}

fn render_bookmark_editor_sheet(
    ui: Ui,
    bookmark_id: Option<String>,
    all_peers: Memo<Vec<AndroidDevPeer>>,
    active_via_peer: Memo<Option<AndroidDevPeer>>,
    p: UiPalette,
) -> AnyElement {
    let existing = bookmark_id.as_deref().and_then(|id| {
        ui.dev_web_bookmarks
            .with_untracked(|list| list.iter().find(|b| b.id == id).cloned())
    });
    let is_edit = existing.is_some();
    let default_peer = existing
        .as_ref()
        .map(|b| b.peer.clone())
        .or_else(|| active_via_peer.get_untracked().map(|item| item.id))
        .or_else(|| all_peers.with_untracked(|list| list.first().map(|item| item.id.clone())))
        .unwrap_or_default();

    let draft_peer = signal(default_peer);
    let draft_title = signal(existing.as_ref().map(|b| b.title.clone()).unwrap_or_default());
    let draft_url = signal(existing.as_ref().map(|b| b.url.clone()).unwrap_or_default());
    let error_msg: Signal<Option<String>> = signal(None);

    let close = move || ui.dev_drawer.set(None);
    let sheet_title = if is_edit {
        "编辑内网服务书签".to_owned()
    } else {
        "添加内网服务书签".to_owned()
    };

    let delete_id = bookmark_id.clone();
    let save_id = bookmark_id;

    let body = view()
        .flex_col()
        .gap(px(12.0))
        .child(
            view()
                .flex_col()
                .gap(px(6.0))
                .child(
                    text("所属节点")
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_2),
                )
                .child(dynamic(move || {
                    let peers = all_peers.get();
                    let selected_id = draft_peer.get();
                    if peers.is_empty() {
                        return view()
                            .px(px(12.0))
                            .py(px(10.0))
                            .rounded(px(14.0))
                            .bg(p.bg_subtle)
                            .child(
                                text("暂无可用成员节点")
                                    .text_size(px(12.5))
                                    .text_color(p.text_3),
                            );
                    }
                    peers.into_iter().fold(
                        view().flex_row().flex_wrap().gap(px(8.0)),
                        |row, peer| {
                            let is_sel = peer.id == selected_id;
                            let pid = peer.id.clone();
                            let label = if is_sel {
                                format!("✓ {}", peer.name)
                            } else {
                                peer.name
                            };
                            row.child(
                                button()
                                    .accessibility_label(Some(SharedString::from(label.clone())))
                                    .min_h(px(48.0))
                                    .min_w(px(48.0))
                                    .px(px(14.0))
                                    .items_center()
                                    .justify_center()
                                    .when(is_sel, |b| {
                                        b.rounded_full()
                                            .bg(p.primary_container)
                                            .border_1()
                                            .border_color(p.accent)
                                    })
                                    .when(!is_sel, |b| {
                                        b.rounded(px(12.0))
                                            .bg(p.bg_subtle)
                                            .border_1()
                                            .border_color(p.border)
                                    })
                                    .on_press(move || {
                                        draft_peer.set(pid.clone());
                                        error_msg.set(None);
                                    })
                                    .child(
                                        text(label)
                                            .text_size(px(13.0))
                                            .font_weight(if is_sel {
                                                FontWeight::SEMIBOLD
                                            } else {
                                                FontWeight::MEDIUM
                                            })
                                            .text_color(if is_sel {
                                                p.on_primary_container
                                            } else {
                                                p.text_2
                                            }),
                                    ),
                            )
                        },
                    )
                })),
        )
        .child(
            view()
                .flex_col()
                .gap(px(6.0))
                .child(
                    text("服务名称")
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_2),
                )
                .child(
                    style_input(input(), p)
                        .h(px(48.0))
                        .rounded(px(14.0))
                        .label("服务名称")
                        .placeholder("例如：开发控制台 / 文档站")
                        .value(move || draft_title.get())
                        .on_change(move |v: &str| {
                            draft_title.set(v.to_owned());
                            error_msg.set(None);
                        }),
                ),
        )
        .child(
            view()
                .flex_col()
                .gap(px(6.0))
                .child(
                    text("内网地址或端口")
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_2),
                )
                .child(
                    style_input(input(), p)
                        .h(px(48.0))
                        .rounded(px(14.0))
                        .label("内网地址或端口")
                        .placeholder(":3000 或 http://127.0.0.1:8080")
                        .value(move || draft_url.get())
                        .on_change(move |v: &str| {
                            draft_url.set(v.to_owned());
                            error_msg.set(None);
                        }),
                ),
        )
        .child(dynamic(move || {
            error_msg.get().map(|err| {
                view()
                    .px(px(12.0))
                    .py(px(8.0))
                    .rounded(px(12.0))
                    .bg(p.red_soft)
                    .border_1()
                    .border_color(p.red_border)
                    .child(text(err).text_size(px(12.0)).text_color(p.red_ink))
            })
        }))
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .pt(px(4.0))
                .child(delete_id.map(|id| {
                    m3_danger_btn(
                        "删除书签",
                        move || {
                            let mut next = ui.dev_web_bookmarks.get_untracked();
                            next.retain(|b| b.id != id);
                            ui.save_dev_web_bookmarks(next);
                            ui.dev_drawer.set(None);
                            ui.show_toast("已删除内网服务书签".into());
                        },
                        p,
                    )
                }))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(m3_tonal_btn("取消", false, false, close, p))
                        .child(m3_filled_btn(
                            "保存书签",
                            false,
                            move || {
                                let peer = draft_peer.get_untracked().trim().to_owned();
                                if peer.is_empty() {
                                    error_msg.set(Some("请选择所属节点".to_owned()));
                                    return;
                                }
                                let normalized_url = match normalize_web_url(&draft_url.get_untracked())
                                {
                                    Ok(url) => url,
                                    Err(err) => {
                                        error_msg.set(Some(err.to_owned()));
                                        return;
                                    }
                                };
                                let title_trimmed = draft_title.get_untracked().trim().to_owned();
                                let title = if title_trimmed.is_empty() {
                                    short_web_host_display(&normalized_url)
                                } else {
                                    title_trimmed
                                };

                                let mut next = ui.dev_web_bookmarks.get_untracked();
                                if let Some(edit_id) = save_id.as_deref() {
                                    if let Some(slot) = next.iter_mut().find(|b| b.id == edit_id) {
                                        slot.peer = peer;
                                        slot.title = title;
                                        slot.url = normalized_url;
                                    }
                                } else {
                                    let id = next_bookmark_id(&next);
                                    next.push(DevWebBookmark {
                                        id,
                                        peer,
                                        title,
                                        url: normalized_url,
                                    });
                                }
                                ui.save_dev_web_bookmarks(next);
                                ui.dev_drawer.set(None);
                                ui.show_toast("已保存内网服务书签".into());
                            },
                            p,
                        )),
                ),
        )
        .into_element();

    m3_bottom_sheet(&p, Some(sheet_title), body, close)
}

fn render_guests_sheet(
    ui: Ui,
    active_guests: Memo<Vec<GuestSummary>>,
    p: UiPalette,
) -> AnyElement {
    let close = move || ui.dev_drawer.set(None);
    let body = dynamic(move || {
        let guests = active_guests.get();
        if guests.is_empty() {
            return view()
                .py(px(12.0))
                .child(
                    text("当前没有活跃的访客链接。")
                        .text_size(px(13.5))
                        .text_color(p.text_2),
                )
                .into_element();
        }
        let total = guests.len();
        let mut group = view().flex_col().gap(px(2.0));
        for (idx, guest) in guests.into_iter().enumerate() {
            let name = guest
                .alias
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("临时访客")
                .to_owned();
            let svc_label = guest_service_label(guest.service);
            let revoke_id = guest.id;
            group = group.child(
                m3_expressive_card(idx, total, p).child(
                    view()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(10.0))
                        .min_h(px(64.0))
                        .px(px(14.0))
                        .py(px(10.0))
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(3.0))
                                .child(
                                    text(name)
                                        .text_size(px(14.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.text_1)
                                        .truncate(),
                                )
                                .child(
                                    text(format!("授权服务：{svc_label}"))
                                        .text_size(px(12.0))
                                        .text_color(p.text_2),
                                ),
                        )
                        .child(m3_danger_btn(
                            "撤销",
                            move || {
                                ui.send(Action::RevokeGuest { id: revoke_id });
                                ui.show_toast("已撤销访客授权".into());
                            },
                            p,
                        )),
                ),
            );
        }
        group.into_element()
    })
    .into_element();

    m3_bottom_sheet(&p, Some("活跃访客链接".to_owned()), body, close)
}

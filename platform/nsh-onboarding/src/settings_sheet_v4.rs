//! Apple-style single-layer Settings Sheet (v4) with 5 subpages:
//! `Root`, `LocalServices`, `Relay`, `Backup`, and `Advanced`.
//!
//! Also hosts shared, platform-neutral settings state/action helpers reused by
//! `settings_win11_v4` (Windows 11 Fluent 2) and `settings_android_v4` (Android 16 M3 Expressive).

use std::{collections::BTreeSet, path::PathBuf, rc::Rc};

use miocube_types::{
    NodeId, VerifyingKeyId,
    device::DeviceAction,
    host_ipc::{LocalApiNetcheckSummary, LocalApiSecret, RelayProbeOutcome, ServeRuleProtocol},
    network_policy::LocalEgressMode,
    virtual_network::{
        SubnetOfferApproval, VirtualNetworkProto, VirtualNetworkRuleEffect,
        VirtualNetworkSelectorDto,
    },
};
use nsh_base::{button, input};
use nsh_core::{
    Color,
    element::{cleanup, dynamic, each, when},
    file_dialog::{FileDialog, FileFilter},
    prelude::*,
};

use crate::{
    Overlay, Route, SettingsSheetPage, Ui,
    devices_v3::{device_name, host_ready},
    node::{
        AclService, AclServiceSummary, Action, BackupExportState, CustomNodeCapability,
        CustomNodeProbeUiState, CustomNodeSpec, DataRelayRule, LocalNetworkPrefs, NetcheckReport,
        NetcheckState, NetworkAccessPolicy, NetworkPolicyValidationError,
        OFFICIAL_CLOUDFLARE_STUN_URL, OFFICIAL_HTTPS_OBSERVER_URL, OFFICIAL_IRC_SIGNALING_URL,
        OFFICIAL_IROH_RELAY_URL, OFFICIAL_MQTT_SIGNALING_URL, ObservationRule,
        ObservationTransportKind, RecoveryCardSource, RelayAuthProbeOutcome, SignalingRule,
        SignalingTransportKind, Snapshot, VerifyRecoveryOutcome, split_url_and_token,
    },
    recovery_v3::{button_row, recovery_save_view},
    terminal_launch::TERMINAL_APP_OPTIONS,
    theme_v4::{AccentPreset, AppearanceMode, PlatformSkin, ThemeConfig, tabular_text, with_tabular_nums},
    ui_icons::{UiIcon, icon_view},
    ui_kit::{
        ButtonVariant, ProgressTone, Tone, UiPalette, action_button, action_button_sm,
        action_button_xs, apple_group_card, apple_list_row, apple_seg_bar, apple_seg_item,
        apple_sheet, badge, grouped_node_id, inline_note, ios_switch, password_strength_score,
        progress_bar, section_block_header,
    },
};

pub(crate) const DEV_SERVICE_ORDER: &[AclService] = &[
    AclService::TcpForward,
    AclService::UdpForward,
    AclService::Terminal,
    AclService::Web,
];

/// Render the single-layer AppleDesktop Settings Sheet for the active subpage.
pub(crate) fn render(ui: Ui, page: SettingsSheetPage, p: UiPalette) -> AnyElement {
    let title = page_title(page);
    let pending_leave: Signal<Option<Option<Overlay>>> = signal(None);

    effect(move || {
        if !ui.net_policy_dirty.get() && pending_leave.with_untracked(Option::is_some) {
            pending_leave.set(None);
        }
    });

    let request_leave = move |target: Option<Overlay>| {
        let on_relay = matches!(
            page,
            SettingsSheetPage::Relay | SettingsSheetPage::RelayFromDiag
        );
        if on_relay && ui.net_policy_dirty.get_untracked() {
            pending_leave.set(Some(target));
        } else {
            pending_leave.set(None);
            match target {
                Some(ov) => ui.overlay.set(Some(ov)),
                None => ui.close_overlay(),
            }
        }
    };

    let back: Option<(String, Rc<dyn Fn()>)> = match page {
        SettingsSheetPage::Root => None,
        SettingsSheetPage::LocalServices | SettingsSheetPage::Relay => Some((
            "进阶能力与调试".to_owned(),
            Rc::new(move || {
                request_leave(Some(Overlay::Settings(SettingsSheetPage::Advanced)))
            }),
        )),
        SettingsSheetPage::RelayFromDiag => Some((
            "连接体检".to_owned(),
            Rc::new(move || request_leave(Some(Overlay::Diag))),
        )),
        SettingsSheetPage::Backup | SettingsSheetPage::Advanced => Some((
            "设置".to_owned(),
            Rc::new(move || request_leave(Some(Overlay::Settings(SettingsSheetPage::Root)))),
        )),
    };

    let leave_guard_banner = dynamic(move || {
        pending_leave.get().map(|target| {
            view()
                .flex_col()
                .gap(px(8.0))
                .p(px(12.0))
                .rounded(px(10.0))
                .bg(p.amber_soft)
                .border_1()
                .border_color(p.amber_border)
                .child(
                    text("接入策略有未保存的修改，离开将丢弃未保存内容。")
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.amber_ink),
                )
                .child(
                    button_row()
                        .justify_end()
                        .child(action_button_xs(
                            "继续编辑",
                            ButtonVariant::Secondary,
                            p,
                            move || pending_leave.set(None),
                        ))
                        .child(action_button_xs(
                            "放弃并离开",
                            ButtonVariant::Danger,
                            p,
                            move || {
                                pending_leave.set(None);
                                ui.net_policy_dirty.set(false);
                                match target.clone() {
                                    Some(ov) => ui.overlay.set(Some(ov)),
                                    None => ui.close_overlay(),
                                }
                            },
                        )),
                )
        })
    });

    let body = match page {
        SettingsSheetPage::Root => root_page(ui, p),
        SettingsSheetPage::LocalServices => local_services_page(ui, p),
        SettingsSheetPage::Relay | SettingsSheetPage::RelayFromDiag => relay_page(ui, p),
        SettingsSheetPage::Backup => backup_page(ui, p),
        SettingsSheetPage::Advanced => advanced_page(ui, p),
    };

    apple_sheet(title, 480.0, back, move || request_leave(None), p)
        .child(leave_guard_banner)
        .child(body)
        .into_element()
}

// ---------------------------------------------------------------------------
// Shared cross-platform business data & action helpers
// ---------------------------------------------------------------------------

pub(crate) const fn page_title(page: SettingsSheetPage) -> &'static str {
    match page {
        SettingsSheetPage::Root => "设置",
        SettingsSheetPage::LocalServices => "开发与私网本机服务",
        SettingsSheetPage::Relay | SettingsSheetPage::RelayFromDiag => "网络中继",
        SettingsSheetPage::Backup => "安全、备份与退出网络",
        SettingsSheetPage::Advanced => "进阶能力与调试",
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct PeerChoice {
    pub(crate) id: NodeId,
    pub(crate) name: String,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct VnSummary {
    pub(crate) loaded: bool,
    pub(crate) supported: bool,
    pub(crate) enabled: bool,
    pub(crate) can_manage_local: bool,
    pub(crate) vip_label: Option<String>,
    pub(crate) unsupported_reason: Option<String>,
    pub(crate) vip_rule_count: usize,
    pub(crate) acl_loaded: bool,
    pub(crate) local_site_count: usize,
}

pub(crate) fn display_name_memo(state: Signal<Snapshot>) -> Memo<String> {
    computed(move || {
        state.with(|s| {
            s.display_name
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| "本机".to_owned())
        })
    })
}

pub(crate) fn advanced_summary_memo(ui: Ui) -> Memo<String> {
    computed(move || {
        let mut active = Vec::new();
        if ui.dev_lens_enabled.get() {
            active.push("远程开发");
        }
        if ui.mesh_lens_enabled.get() {
            active.push("虚拟私网");
        }
        if ui.developer_debug.get() {
            active.push("诊断条");
        }
        if active.is_empty() {
            "默认关闭".to_owned()
        } else {
            active.join(" · ")
        }
    })
}

pub(crate) fn relay_summary_memo(ui: Ui) -> Memo<String> {
    computed(move || {
        ui.state.with(|s| match &s.netcheck {
            NetcheckState::Ready(report) => preferred_relay_brief(report),
            _ => relay_state_brief(s),
        })
    })
}

pub(crate) fn services_memo(state: Signal<Snapshot>) -> Memo<Vec<AclServiceSummary>> {
    computed(move || {
        state.with(|s| {
            s.host_features
                .as_ref()
                .and_then(|f| f.local_acl.as_ref())
                .map(|acl| acl.services.clone())
                .unwrap_or_default()
        })
    })
}

pub(crate) fn peers_memo(state: Signal<Snapshot>) -> Memo<Vec<PeerChoice>> {
    computed(move || {
        state.with(|s| {
            s.devices
                .iter()
                .filter(|d| !d.own)
                .filter_map(|d| {
                    Some(PeerChoice {
                        id: d.id.parse().ok()?,
                        name: device_name(d),
                    })
                })
                .collect::<Vec<_>>()
        })
    })
}

pub(crate) fn local_verifying_key(s: &Snapshot) -> Option<VerifyingKeyId> {
    s.devices
        .iter()
        .find(|d| d.own)
        .and_then(|d| d.id.parse::<NodeId>().ok())
        .map(|nid| VerifyingKeyId::from_bytes(*nid.as_bytes()))
}

pub(crate) fn acl_peer_allowed(
    members_default_allow: bool,
    peer_rules: &std::collections::BTreeMap<NodeId, bool>,
    peer: &NodeId,
) -> bool {
    if members_default_allow {
        peer_rules.get(peer) != Some(&false)
    } else {
        peer_rules.get(peer) == Some(&true)
    }
}

pub(crate) fn is_daily_service(service: AclService) -> bool {
    matches!(
        service,
        AclService::DesktopStream
            | AclService::DesktopInput
            | AclService::Clipboard
            | AclService::Files
            | AclService::Notifications
    )
}

pub(crate) fn local_service_meta(service: AclService) -> (UiIcon, &'static str, &'static str) {
    match service {
        AclService::DesktopStream => (
            UiIcon::Monitor,
            "桌面串流",
            "开启即默认放行同网正式成员观看本机画面与音频，可对单设备单独禁止",
        ),
        AclService::DesktopInput => (
            UiIcon::CrossScreen,
            "跨屏键鼠",
            "开启即默认放行同网正式成员无缝移入键鼠控制，可对单设备单独禁止",
        ),
        AclService::Clipboard => (
            UiIcon::Clipboard,
            "剪贴板同步",
            "开启即默认与同网正式成员同步文本与图片剪贴板，可对单设备单独禁止",
        ),
        AclService::Files => (
            UiIcon::File,
            "文件接收",
            "开启即默认接收同网正式成员发送的文件，可对单设备单独禁止",
        ),
        AclService::Notifications => (
            UiIcon::Mobile,
            "通知同步",
            "开启即默认与同网正式成员同步本机通知，可对单设备单独禁止",
        ),
        AclService::TcpForward => (UiIcon::Link, "TCP 端口转发", "向授权设备开放白名单中的 TCP 端口"),
        AclService::UdpForward => (UiIcon::Link, "UDP 端口转发", "向授权设备开放白名单中的 UDP 端口"),
        AclService::Terminal => (UiIcon::Terminal, "远程终端", "允许授权设备打开本机命令行"),
        AclService::Web => (UiIcon::Server, "本地 Web 服务", "允许授权设备访问本机开放的网页服务"),
    }
}

pub(crate) fn mount_vn_acl_autoload_effect(ui: Ui) {
    let state = ui.state;
    let vn_acl_requested = signal(false);
    effect(move || {
        let mesh_on = ui.mesh_lens_enabled.get();
        let (enabled, needs_refresh) = state.with(|s| {
            if !mesh_on {
                return (false, false);
            }
            let Some(vn) = s.virtual_network.as_ref() else {
                return (false, false);
            };
            if !vn.enabled {
                return (false, false);
            }
            let local_vk = local_verifying_key(s);
            let has_local_rules = s
                .acl_view()
                .rules()
                .is_some_and(|acl| Some(acl.provider) == local_vk);
            (true, !has_local_rules)
        });
        if !enabled {
            vn_acl_requested.set(false);
        } else if needs_refresh && !vn_acl_requested.get_untracked() {
            vn_acl_requested.set(true);
            ui.send(Action::RefreshVirtualNetworkAcl { provider: None });
        }
    });
}

pub(crate) fn serve_port_count_memo(ui: Ui, service: AclService) -> Memo<usize> {
    computed(move || {
        if !matches!(service, AclService::TcpForward | AclService::UdpForward) {
            return 0usize;
        }
        ui.state.with(|s| {
            s.host_features
                .as_ref()
                .and_then(|f| f.serve_rules.as_deref())
                .map(|rules| {
                    rules
                        .iter()
                        .filter(|r| {
                            r.enabled
                                && match service {
                                    AclService::TcpForward => {
                                        r.protocol != ServeRuleProtocol::Udp
                                    }
                                    AclService::UdpForward => {
                                        r.protocol == ServeRuleProtocol::Udp
                                    }
                                    _ => false,
                                }
                        })
                        .count()
                })
                .unwrap_or(0)
        })
    })
}

pub(crate) fn vn_summary_memo(state: Signal<Snapshot>) -> Memo<VnSummary> {
    computed(move || {
        state.with(|s| {
            let local_vk = local_verifying_key(s);
            let Some(vn) = s.virtual_network.as_ref() else {
                return VnSummary {
                    loaded: false,
                    supported: false,
                    enabled: false,
                    can_manage_local: false,
                    vip_label: None,
                    unsupported_reason: None,
                    vip_rule_count: 0,
                    acl_loaded: false,
                    local_site_count: 0,
                };
            };
            let local_rules = s
                .acl_view()
                .rules()
                .filter(|acl| Some(acl.provider) == local_vk);
            let acl_loaded = local_rules.is_some();
            let vip_rule_count = local_rules.map(|acl| acl.virtual_ip_rules.len()).unwrap_or(0);
            let local_site_count = vn
                .routes
                .iter()
                .filter(|route| {
                    route.offers.iter().any(|o| {
                        Some(o.provider) == local_vk
                            && matches!(
                                o.approval,
                                SubnetOfferApproval::Approved | SubnetOfferApproval::Pending
                            )
                    })
                })
                .count();
            let vip_label = vn.local_ipv4.clone().or_else(|| vn.local_ipv6.clone());
            VnSummary {
                loaded: true,
                supported: vn.supported,
                enabled: vn.enabled,
                can_manage_local: vn.can_manage_local,
                vip_label,
                unsupported_reason: vn.unsupported_reason.clone(),
                vip_rule_count,
                acl_loaded,
                local_site_count,
            }
        })
    })
}

pub(crate) fn clear_local_vip_rules(ui: Ui) {
    let rules = ui.state.with_untracked(|s| {
        let local_vk = local_verifying_key(s);
        s.acl_view()
            .rules()
            .filter(|acl| Some(acl.provider) == local_vk)
            .map(|acl| acl.virtual_ip_rules.clone())
            .unwrap_or_default()
    });
    for rule in rules {
        ui.send(Action::SetVirtualIpRule {
            provider: None,
            peers: vec![rule.peer],
            selector: rule.selector,
            effect: None,
        });
    }
    ui.show_toast("已清空本机 VIP 入站规则，恢复严格隔离".to_owned());
}

pub(crate) fn allow_peers_ping_ssh(ui: Ui, peers: Memo<Vec<PeerChoice>>) {
    let target_peers: Vec<VerifyingKeyId> = peers.with_untracked(|ps| {
        ps.iter()
            .map(|peer| VerifyingKeyId::from_bytes(*peer.id.as_bytes()))
            .collect()
    });
    if !target_peers.is_empty() {
        ui.send(Action::SetVirtualIpRule {
            provider: None,
            peers: target_peers.clone(),
            selector: VirtualNetworkSelectorDto {
                proto: Some(VirtualNetworkProto::Icmp),
                port_start: None,
                port_end: None,
            },
            effect: Some(VirtualNetworkRuleEffect::Allow),
        });
        ui.send(Action::SetVirtualIpRule {
            provider: None,
            peers: target_peers,
            selector: VirtualNetworkSelectorDto {
                proto: Some(VirtualNetworkProto::Tcp),
                port_start: Some(22),
                port_end: Some(22),
            },
            effect: Some(VirtualNetworkRuleEffect::Allow),
        });
        ui.show_toast("已放行所有成员 Ping 与 SSH (:22) 访问本机 VIP".to_owned());
    }
}

pub(crate) fn allow_peers_all_ports(ui: Ui, peers: Memo<Vec<PeerChoice>>) {
    let target_peers: Vec<VerifyingKeyId> = peers.with_untracked(|ps| {
        ps.iter()
            .map(|peer| VerifyingKeyId::from_bytes(*peer.id.as_bytes()))
            .collect()
    });
    if !target_peers.is_empty() {
        ui.send(Action::SetVirtualIpRule {
            provider: None,
            peers: target_peers,
            selector: VirtualNetworkSelectorDto {
                proto: None,
                port_start: None,
                port_end: None,
            },
            effect: Some(VirtualNetworkRuleEffect::Allow),
        });
        ui.show_toast("已放行所有成员访问本机全部私网端口".to_owned());
    }
}

pub(crate) fn open_dev_ports(ui: Ui) {
    if !ui.dev_lens_enabled.get_untracked() {
        ui.set_dev_lens_enabled(true);
    }
    ui.close_overlay();
    ui.navigate(Route::Dev);
}

pub(crate) fn dispatch_leave_local_network(ui: Ui, close_overlay: bool) {
    let target = ui.state.with_untracked(|s| {
        s.devices.iter().find(|d| d.own).and_then(|d| {
            let ok = !d.administrator || s.holds_genesis;
            ok.then(|| d.id.clone())
        })
    });
    if let Some(id) = target {
        ui.send(Action::Manage(id, DeviceAction::Leave));
        if close_overlay {
            ui.close_overlay();
        }
    }
}

pub(crate) fn member_relay_status_memo(ui: Ui) -> Memo<Option<Option<bool>>> {
    #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
    {
        computed(move || {
            ui.state.with(|s| {
                let line = s.links.diagnostic(&s.devices).link_line;
                match line.rsplit_once(" · ").map(|(_, tail)| tail) {
                    Some("中继开") => Some(Some(true)),
                    Some("中继关") => Some(Some(false)),
                    Some("中继禁用") => Some(None),
                    _ => None,
                }
            })
        })
    }
    #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
    {
        let _ = ui;
        computed(|| None)
    }
}

pub(crate) const fn member_relay_supported() -> bool {
    cfg!(any(
        windows,
        target_os = "android",
        test,
        not(feature = "host-runtime")
    ))
}

pub(crate) fn set_member_relay_enabled(ui: Ui, next: bool) {
    #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
    {
        ui.send(Action::MemberDataRelayEnabled(next));
    }
    #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
    {
        let _ = (ui, next);
    }
}

pub(crate) fn theme_accent_swatch(preset: AccentPreset) -> Color {
    rgb(preset.preview_rgb()).to_packed()
}

/// Soft paired secondary tone for Android 16 Material 3 two-tone color discs.
pub(crate) fn theme_accent_secondary_swatch(preset: AccentPreset) -> Color {
    let hex = match preset {
        AccentPreset::Blue => 0x8ec5ff,
        AccentPreset::Indigo => 0xb3b2f8,
        AccentPreset::Teal => 0x79d2d8,
        AccentPreset::Green => 0x8ad69b,
        AccentPreset::Amber => 0xf6c27a,
        AccentPreset::Coral => 0xf49b9c,
    };
    rgb(hex).to_packed()
}

pub(crate) fn switch_theme_appearance(ui: Ui, mode: AppearanceMode) {
    let mut next = ui.theme_config.get_untracked();
    if next.appearance != mode {
        next.appearance = mode;
        ui.set_theme_config(next);
    }
}

pub(crate) fn switch_theme_accent(ui: Ui, accent: AccentPreset) {
    let mut next = ui.theme_config.get_untracked();
    if next.accent != accent || next.use_dynamic_system_accent {
        next.accent = accent;
        next.use_dynamic_system_accent = false;
        ui.set_theme_config(next);
    }
}

pub(crate) fn toggle_dynamic_accent(ui: Ui, enabled: bool) {
    let mut next = ui.theme_config.get_untracked();
    if next.use_dynamic_system_accent != enabled {
        next.use_dynamic_system_accent = enabled;
        ui.set_theme_config(next);
    }
}

pub(crate) fn appearance_summary(cfg: ThemeConfig) -> String {
    let accent_label = if cfg.use_dynamic_system_accent {
        "动态系统色"
    } else {
        cfg.accent.label()
    };
    format!("{} · {}", cfg.appearance.label(), accent_label)
}

// ---------------------------------------------------------------------------
// Subpage 1: Root (macOS Sequoia / AppleDesktop Sheet)
// ---------------------------------------------------------------------------

fn root_page(ui: Ui, p: UiPalette) -> AnyElement {
    let state = ui.state;
    let editing_name = ui.settings_editing_name;
    let name_draft = ui.settings_name_draft;

    let display_name = display_name_memo(state);
    let has_alias = computed(move || state.with(|s| s.has_device_alias));
    let advanced_summary_text = advanced_summary_memo(ui);

    // Row 1: Local device name (inline rename + reset to system default)
    let row_name = view()
        .flex_col()
        .w_full()
        .child(
            apple_list_row(p, false)
                .child(
                    view()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.0))
                        .gap(px(2.0))
                        .child(row_title("本机名称", p))
                        .child(
                            text(move || {
                                let name = display_name.get();
                                if has_alias.get() {
                                    format!("{name}（自定义）")
                                } else {
                                    format!("{name}（系统默认）")
                                }
                            })
                            .text_size(px(12.0))
                            .text_color(p.text_2),
                        ),
                )
                .child(dynamic(move || {
                    if editing_name.get() {
                        action_button_xs("收起", ButtonVariant::Ghost, p, move || {
                            editing_name.set(false);
                        })
                        .into_element()
                    } else {
                        view()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(has_alias.get().then(|| {
                                action_button_xs("恢复默认", ButtonVariant::Ghost, p, move || {
                                    ui.send(Action::UseSystemName);
                                })
                            }))
                            .child(action_button_xs("编辑", ButtonVariant::Secondary, p, move || {
                                name_draft.set(display_name.get_untracked());
                                editing_name.set(true);
                            }))
                            .into_element()
                    }
                })),
        )
        .child(when(
            move || editing_name.get(),
            move || {
                view()
                    .flex_col()
                    .gap(px(8.0))
                    .px(px(14.0))
                    .pb(px(12.0))
                    .child(
                        style_input(input(), p)
                            .label("本机名称")
                            .placeholder("输入新名称")
                            .value(move || name_draft.get())
                            .on_change(move |value: &str| name_draft.set(value.to_owned())),
                    )
                    .child(
                        view()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap(px(8.0))
                            .child(dynamic(move || {
                                let trimmed_non_empty =
                                    !name_draft.with(|v| v.trim().is_empty());
                                action_button(
                                    "保存名称",
                                    ButtonVariant::Primary,
                                    trimmed_non_empty,
                                    move || {
                                        let trimmed = name_draft.get_untracked().trim().to_owned();
                                        if !trimmed.is_empty() {
                                            ui.send(Action::SaveAlias(trimmed));
                                            editing_name.set(false);
                                        }
                                    },
                                    p,
                                )
                            }))
                            .child(when(
                                move || has_alias.get(),
                                move || {
                                    action_button_sm(
                                        "恢复默认",
                                        ButtonVariant::Secondary,
                                        p,
                                        move || {
                                            ui.send(Action::UseSystemName);
                                            editing_name.set(false);
                                        },
                                    )
                                },
                            ))
                            .child(action_button_sm("取消", ButtonVariant::Ghost, p, move || {
                                editing_name.set(false);
                            })),
                    )
            },
        ));

    // Row 2: Close to tray (desktop) / auto-start on boot (Android)
    let row_tray = tray_or_boot_row(ui, p);

    // Row 3: Background sync & pause/resume connection
    let row_sync = sync_pause_row(ui, p);

    // Appearance section (macOS System Settings style: miniature desktop cards + accent dots)
    let appearance_section = apple_appearance_section(ui, p);

    // Security & diagnostics card
    let row_backup = nav_row(
        "安全、备份与退出网络",
        Some("加密备份、离线恢复卡校验与退出当前网络"),
        || "备份与恢复".to_owned(),
        false,
        move || ui.overlay.set(Some(Overlay::Settings(SettingsSheetPage::Backup))),
        p,
    );

    let row_diag = nav_row(
        "连接体检",
        Some("检查本机网络路径、穿透能力与服务健康状态"),
        || "开始检测".to_owned(),
        true,
        move || ui.open_diag(None),
        p,
    );

    // Subtle footer entry: Advanced capabilities & debugging
    let advanced_entry = button()
        .accessibility_label(Some(SharedString::from("进阶能力与调试")))
        .w_full()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .px(px(14.0))
        .py(px(11.0))
        .rounded(px(12.0))
        .bg(Color::TRANSPARENT)
        .hover(|s| s.bg(p.bg_hover))
        .on_press(move || ui.overlay.set(Some(Overlay::Settings(SettingsSheetPage::Advanced))))
        .child(
            text("进阶能力与调试")
                .text_size(px(13.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.text_2),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(
                    text(move || advanced_summary_text.get())
                        .text_size(px(12.0))
                        .text_color(p.text_3),
                )
                .child(text("›").text_size(px(15.0)).text_color(p.text_3)),
        );

    let quit_section = desktop_quit_card(ui, p);

    view()
        .flex_col()
        .gap(px(12.0))
        .child(
            apple_group_card(p)
                .child(row_name)
                .child(row_tray)
                .child(row_sync),
        )
        .child(appearance_section)
        .child(apple_group_card(p).child(row_backup).child(row_diag))
        .child(advanced_entry)
        .child(quit_section)
        .into_element()
}

fn apple_appearance_section(ui: Ui, p: UiPalette) -> View {
    view()
        .flex_col()
        .gap(px(6.0))
        .child(section_block_header("外观", p))
        .child(
            apple_group_card(p)
                // Miniature desktop theme cards (System / Light / Dark)
                .child(
                    view()
                        .flex_col()
                        .gap(px(10.0))
                        .px(px(14.0))
                        .py(px(12.0))
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(8.0))
                                .child(row_title("主题模式", p))
                                .child(
                                    text(move || ui.theme_config.get().appearance.label())
                                        .text_size(px(12.0))
                                        .text_color(p.text_3),
                                ),
                        )
                        .child(dynamic(move || {
                            let active_mode = ui.theme_config.get().appearance;
                            AppearanceMode::ALL.into_iter().fold(
                                view().flex_row().items_stretch().gap(px(10.0)).w_full(),
                                |row, mode| {
                                    row.child(apple_theme_preview_card(
                                        mode,
                                        active_mode == mode,
                                        p,
                                        move || switch_theme_appearance(ui, mode),
                                    ))
                                },
                            )
                        })),
                )
                // Accent color row: 6 glossy color dots with center pip when selected
                .child(
                    apple_list_row(p, true)
                        .child(
                            view()
                                .flex_col()
                                .gap(px(2.0))
                                .child(row_title("强调色", p))
                                .child(
                                    text(move || ui.theme_config.get().accent.label())
                                        .text_size(px(12.0))
                                        .text_color(p.text_2),
                                ),
                        )
                        .child(dynamic(move || {
                            let active_accent = ui.theme_config.get().accent;
                            AccentPreset::ALL.into_iter().fold(
                                view().flex_row().items_center().gap(px(8.0)),
                                |row, preset| {
                                    let selected = active_accent == preset;
                                    let swatch = theme_accent_swatch(preset);
                                    row.child(
                                        button()
                                            .accessibility_label(Some(SharedString::from(
                                                preset.label(),
                                            )))
                                            .size(px(24.0))
                                            .rounded_full()
                                            .items_center()
                                            .justify_center()
                                            .when(selected, |b| {
                                                b.border_2().border_color(p.accent).p(px(2.0))
                                            })
                                            .on_press(move || switch_theme_accent(ui, preset))
                                            .child(
                                                view()
                                                    .size(px(if selected { 16.0 } else { 20.0 }))
                                                    .rounded_full()
                                                    .bg(swatch)
                                                    .items_center()
                                                    .justify_center()
                                                    .child(selected.then(|| {
                                                        view()
                                                            .size(px(6.0))
                                                            .rounded_full()
                                                            .bg(crate::theme_v4::swatch_check_color(
                                                                preset.preview_rgb(),
                                                            ))
                                                    })),
                                            ),
                                    )
                                },
                            )
                        })),
                ),
        )
}

fn apple_theme_preview_card(
    mode: AppearanceMode,
    selected: bool,
    p: UiPalette,
    on_press: impl Fn() + 'static,
) -> AnyElement {
    let (_, light_p) = ThemeConfig {
        appearance: AppearanceMode::Light,
        accent: AccentPreset::Blue,
        use_dynamic_system_accent: false,
    }
    .resolve_palette(PlatformSkin::AppleDesktop, false, None);
    let (_, dark_p) = ThemeConfig {
        appearance: AppearanceMode::Dark,
        accent: AccentPreset::Blue,
        use_dynamic_system_accent: false,
    }
    .resolve_palette(PlatformSkin::AppleDesktop, true, None);

    let preview_half = |half_p: UiPalette| {
        view()
            .flex_1()
            .h_full()
            .bg(half_p.bg_canvas)
            .flex_col()
            .p(px(5.0))
            .gap(px(3.0))
            .child(
                view()
                    .h(px(6.0))
                    .w_full()
                    .rounded(px(2.0))
                    .bg(half_p.bg_card)
                    .border_1()
                    .border_color(half_p.border),
            )
            .child(
                view()
                    .flex_1()
                    .w_full()
                    .flex_row()
                    .gap(px(3.0))
                    .child(view().w(px(12.0)).h_full().rounded(px(2.0)).bg(half_p.bg_rail))
                    .child(
                        view()
                            .flex_1()
                            .h_full()
                            .rounded(px(2.0))
                            .bg(half_p.bg_card)
                            .border_1()
                            .border_color(half_p.border),
                    ),
            )
    };

    let thumbnail = match mode {
        AppearanceMode::Light => view()
            .w_full()
            .h(px(46.0))
            .rounded(px(8.0))
            .overflow_hidden()
            .flex_row()
            .child(preview_half(light_p)),
        AppearanceMode::Dark => view()
            .w_full()
            .h(px(46.0))
            .rounded(px(8.0))
            .overflow_hidden()
            .flex_row()
            .child(preview_half(dark_p)),
        AppearanceMode::System => view()
            .w_full()
            .h(px(46.0))
            .rounded(px(8.0))
            .overflow_hidden()
            .flex_row()
            .child(preview_half(light_p))
            .child(preview_half(dark_p)),
    };

    button()
        .accessibility_label(Some(SharedString::from(mode.label())))
        .flex_1()
        .flex_col()
        .items_center()
        .gap(px(5.0))
        .p(px(4.0))
        .rounded(px(10.0))
        .bg(Color::TRANSPARENT)
        .hover(|s| s.bg(p.bg_hover))
        .on_press(on_press)
        .child(
            view()
                .w_full()
                .rounded(px(9.0))
                .when(selected, |v| v.border_2().border_color(p.accent))
                .when(!selected, |v| v.border_1().border_color(p.border_strong))
                .overflow_hidden()
                .child(thumbnail),
        )
        .child(
            text(mode.label())
                .text_size(px(11.5))
                .font_weight(if selected {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::NORMAL
                })
                .text_color(if selected { p.accent } else { p.text_2 }),
        )
        .into_element()
}

fn tray_or_boot_row(ui: Ui, p: UiPalette) -> View {
    #[cfg(windows)]
    {
        let is_service = computed(move || ui.state.with(|s| s.runtime_mode.is_service_attached()));
        apple_list_row(p, true)
            .child(
                view()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.0))
                    .gap(px(2.0))
                    .child(row_title("关闭窗口时收入托盘常驻", p))
                    .child(
                        text(move || {
                            if is_service.get() {
                                "关闭主窗口时隐藏到系统托盘；后台系统服务已随开机自动运行。"
                            } else {
                                "关闭主窗口时隐藏到系统托盘并保持在线，不退出应用。"
                            }
                        })
                        .text_size(px(12.0))
                        .text_color(p.text_2),
                    ),
            )
            .child(ios_switch(
                Some(SharedString::from("关闭窗口时收入托盘常驻")),
                move || ui.close_to_tray.get(),
                false,
                false,
                move |next| ui.set_close_to_tray(next),
                p,
            ))
    }

    #[cfg(target_os = "android")]
    {
        let boot_enabled = computed(move || {
            ui.state
                .with(|s| matches!(s.auto_start_on_boot, Some(Ok(true))))
        });
        let boot_ready =
            computed(move || ui.state.with(|s| matches!(s.auto_start_on_boot, Some(Ok(_)))));
        apple_list_row(p, true)
            .child(
                view()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.0))
                    .gap(px(2.0))
                    .child(row_title("开机自动启动", p))
                    .child(
                        text(move || {
                            ui.state.with(|s| {
                                if let Some(err) = &s.auto_start_write_error {
                                    format!("保存失败：{}", crate::sanitize_diagnostic_text(err))
                                } else if let Some(Err(err)) = &s.auto_start_on_boot {
                                    format!("无法读取：{}", crate::sanitize_diagnostic_text(err))
                                } else {
                                    "设备重启后自动启动 MioCube 后台服务。".to_owned()
                                }
                            })
                        })
                        .text_size(px(12.0))
                        .text_color(p.text_2),
                    ),
            )
            .child(dynamic(move || {
                ios_switch(
                    Some(SharedString::from("开机自动启动")),
                    move || boot_enabled.get(),
                    !boot_ready.get(),
                    false,
                    move |next| ui.send(Action::SetAutoStartOnBoot(next)),
                    p,
                )
            }))
    }

    #[cfg(not(any(windows, target_os = "android")))]
    {
        apple_list_row(p, true)
            .child(
                view()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.0))
                    .gap(px(2.0))
                    .child(row_title("关闭窗口时收入托盘常驻", p))
                    .child(
                        text("仅桌面托盘宿主支持收入系统托盘。")
                            .text_size(px(12.0))
                            .text_color(p.text_2),
                    ),
            )
            .child(ios_switch(
                Some(SharedString::from("关闭窗口时收入托盘常驻")),
                move || ui.close_to_tray.get(),
                true,
                false,
                move |_| (),
                p,
            ))
    }
}

fn sync_pause_row(ui: Ui, p: UiPalette) -> View {
    let paused = computed(move || ui.state.with(|s| s.network_paused));
    apple_list_row(p, true)
        .child(
            view()
                .flex_col()
                .flex_1()
                .min_w(px(0.0))
                .gap(px(2.0))
                .child(row_title("后台保活与同步", p))
                .child(
                    text(move || {
                        if paused.get() {
                            "联网协作已暂停，保留本机身份与配置，可随时恢复连接。"
                        } else {
                            "保持后台在线并同步跨设备协作通道。"
                        }
                    })
                    .text_size(px(12.0))
                    .text_color(p.text_2),
                ),
        )
        .child(ios_switch(
            Some(SharedString::from("后台保活与同步")),
            move || !paused.get(),
            false,
            false,
            move |active| {
                ui.send(if active {
                    Action::ResumeNetwork
                } else {
                    Action::PauseNetwork
                });
            },
            p,
        ))
}

fn desktop_quit_card(ui: Ui, p: UiPalette) -> Option<AnyElement> {
    #[cfg(any(windows, all(target_os = "linux", feature = "linux-gui")))]
    {
        let mode = computed(move || ui.state.with(|s| s.runtime_mode.clone()));
        Some(
            apple_group_card(p)
                .child(dynamic(move || {
                    let blocker = ui.state.with(|s| s.desktop_exit_blocker());
                    let is_service = mode.get().is_service_attached();
                    let (detail, label) = if is_service {
                        (
                            "关闭桌面界面后，底层服务将继续保持基础连接；重新打开 MioCube 即恢复。",
                            "退出应用",
                        )
                    } else {
                        ("停止本机节点并断开当前网络连接。", "退出 MioCube")
                    };
                    let btn = if blocker.is_some() {
                        crate::ui_kit::action_button_sm_disabled(label, ButtonVariant::Danger, p)
                    } else {
                        action_button_sm(label, ButtonVariant::Danger, p, move || ui.quit())
                    };
                    apple_list_row(p, false)
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(row_title("退出应用", p))
                                .child(
                                    text(blocker.unwrap_or(detail))
                                        .text_size(px(12.0))
                                        .text_color(p.text_2),
                                ),
                        )
                        .child(btn)
                }))
                .into_element(),
        )
    }
    #[cfg(not(any(windows, all(target_os = "linux", feature = "linux-gui"))))]
    {
        let _ = (ui, p);
        None
    }
}

fn nav_row(
    title: &'static str,
    subtitle: Option<&'static str>,
    trailing: impl Fn() -> String + 'static,
    border_top: bool,
    on_press: impl Fn() + 'static,
    p: UiPalette,
) -> AnyElement {
    button()
        .accessibility_label(Some(SharedString::from(title)))
        .w_full()
        .bg(Color::TRANSPARENT)
        .hover(|s| s.bg(p.bg_hover))
        .on_press(on_press)
        .child(
            apple_list_row(p, border_top)
                .w_full()
                .child(
                    view()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.0))
                        .gap(px(2.0))
                        .child(row_title(title, p))
                        .child(subtitle.map(|line| {
                            text(line).text_size(px(12.0)).text_color(p.text_2)
                        })),
                )
                .child(
                    view()
                        .flex_row()
                        .flex_shrink_0()
                        .items_center()
                        .gap(px(6.0))
                        .child(text(trailing).text_size(px(12.0)).text_color(p.text_3))
                        .child(text("›").text_size(px(16.0)).text_color(p.text_3)),
                ),
        )
        .into_element()
}

// ---------------------------------------------------------------------------
// Subpage 2: LocalServices (Dev 4 + Virtual Network inbound rules)
// ---------------------------------------------------------------------------

fn local_services_page(ui: Ui, p: UiPalette) -> AnyElement {
    let state = ui.state;
    let services = services_memo(state);
    let peers = peers_memo(state);
    let live = computed(move || state.with(host_ready));

    mount_vn_acl_autoload_effect(ui);

    let expanded_limit_service: Signal<Option<AclService>> = signal(None);

    view()
        .flex_col()
        .gap(px(14.0))
        .child(
            text(move || match (ui.dev_lens_enabled.get(), ui.mesh_lens_enabled.get()) {
                (true, true) => "日常协作能力请在首页对应卡片直接管理；本页用于管理远程开发白名单与虚拟私网入站规则。",
                (true, false) => "日常协作能力请在首页对应卡片直接管理；本页用于管理远程开发服务的本机白名单放行。",
                (false, true) => "日常协作能力请在首页对应卡片直接管理；本页用于管理本机的虚拟私网入站规则。",
                (false, false) => "日常协作能力请在首页对应卡片直接管理。",
            })
            .text_size(px(12.5))
            .text_color(p.text_2),
        )
        .child(when(
            move || !ui.dev_lens_enabled.get() && !ui.mesh_lens_enabled.get(),
            move || {
                inline_note(
                    "尚未开启「远程开发」或「虚拟私网」模式；可在上一页按需开启。",
                    Tone::Neutral,
                    p,
                )
            },
        ))
        .child(when(
            move || {
                (ui.dev_lens_enabled.get() || ui.mesh_lens_enabled.get())
                    && services.with(Vec::is_empty)
            },
            move || inline_note("正在同步本机服务列表…", Tone::Neutral, p),
        ))
        .child(when(
            move || ui.dev_lens_enabled.get(),
            move || {
                service_group_section(
                    "远程开发服务",
                    DEV_SERVICE_ORDER,
                    ui,
                    services,
                    peers,
                    live,
                    expanded_limit_service,
                    p,
                )
            },
        ))
        .child(when(
            move || ui.mesh_lens_enabled.get(),
            move || virtual_network_inbound_section(ui, peers, live, p),
        ))
        .into_element()
}

fn service_group_section(
    title: &'static str,
    order: &'static [AclService],
    ui: Ui,
    services: Memo<Vec<AclServiceSummary>>,
    peers: Memo<Vec<PeerChoice>>,
    live: Memo<bool>,
    expanded_limit_service: Signal<Option<AclService>>,
    p: UiPalette,
) -> AnyElement {
    let rows = computed(move || {
        services.with(|all| {
            order
                .iter()
                .filter_map(|kind| all.iter().find(|entry| entry.service == *kind).cloned())
                .collect::<Vec<_>>()
        })
    });
    when(
        move || !rows.with(Vec::is_empty),
        move || {
            view()
                .flex_col()
                .gap(px(6.0))
                .child(section_block_header(title, p))
                .child(apple_group_card(p).child(each(
                    rows,
                    |row| row.service.as_str(),
                    move |row, index| {
                        service_item_row(ui, row, index, peers, live, expanded_limit_service, p)
                    },
                )))
        },
    )
    .into_element()
}

fn service_item_row(
    ui: Ui,
    row: ReadSignal<AclServiceSummary>,
    index: ReadSignal<usize>,
    peers: Memo<Vec<PeerChoice>>,
    live: Memo<bool>,
    expanded_limit_service: Signal<Option<AclService>>,
    p: UiPalette,
) -> AnyElement {
    let service = row.with_untracked(|r| r.service);
    let (icon, name, desc) = local_service_meta(service);
    let can_edit = computed(move || {
        live.get() && row.with(|r| r.supported || service == AclService::Notifications)
    });
    let web_needs_setup =
        computed(move || service == AclService::Web && !row.with(|r| r.enabled));
    let enabled_sig = computed(move || row.with(|r| r.enabled));
    let is_subtractive =
        computed(move || is_daily_service(service) && row.with(|r| r.members_default_allow));
    let denied_peers = computed(move || {
        peers.with(|all| {
            row.with(|r| {
                all.iter()
                    .filter(|peer| r.peer_rules.get(&peer.id) == Some(&false))
                    .cloned()
                    .collect::<Vec<_>>()
            })
        })
    });
    let allowed_peers = computed(move || {
        peers.with(|all| {
            row.with(|r| {
                all.iter()
                    .filter(|peer| r.peer_rules.get(&peer.id) != Some(&false))
                    .cloned()
                    .collect::<Vec<_>>()
            })
        })
    });
    let is_limit_expanded = computed(move || expanded_limit_service.get() == Some(service));
    let serve_port_count = serve_port_count_memo(ui, service);

    view()
        .flex_col()
        .w_full()
        .when(index.get_untracked() > 0, |v| {
            v.border_t_1().border_t_color(p.border)
        })
        .child(
            apple_list_row(p, false)
                .child(
                    view()
                        .flex_row()
                        .flex_1()
                        .min_w(px(0.0))
                        .items_center()
                        .gap(px(10.0))
                        .child(
                            view()
                                .size(px(28.0))
                                .flex_shrink_0()
                                .rounded(px(8.0))
                                .bg(p.bg_subtle)
                                .items_center()
                                .justify_center()
                                .child(icon_view(icon, 15.0, p.text_2)),
                        )
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(row_title(name, p))
                                .child(
                                    text(move || {
                                        if !row.with(|r| r.supported)
                                            && service != AclService::Notifications
                                        {
                                            "当前宿主不支持此服务".to_owned()
                                        } else if web_needs_setup.get() {
                                            "请先在宿主中配置并启动 Web 服务".to_owned()
                                        } else if matches!(
                                            service,
                                            AclService::TcpForward | AclService::UdpForward
                                        ) {
                                            let count = serve_port_count.get();
                                            format!(
                                                "开启后，仅转发你在「开发」页白名单开放的端口（当前在「开发」页开放了 {count} 个本地端口）"
                                            )
                                        } else {
                                            desc.to_owned()
                                        }
                                    })
                                    .text_size(px(12.0))
                                    .text_color(p.text_2),
                                ),
                        ),
                )
                .child(dynamic(move || {
                    let disabled = !can_edit.get() || web_needs_setup.get();
                    ios_switch(
                        Some(SharedString::from(format!("{name}开关"))),
                        move || enabled_sig.get(),
                        disabled,
                        false,
                        move |next| {
                            ui.send(Action::SetLocalServiceEnabled {
                                service,
                                enabled: next,
                            });
                        },
                        p,
                    )
                })),
        )
        .child(when(
            move || enabled_sig.get(),
            move || {
                view()
                    .flex_col()
                    .gap(px(8.0))
                    .px(px(14.0))
                    .pb(px(12.0))
                    .child(service_acl_body(
                        ui,
                        service,
                        name,
                        row,
                        peers,
                        can_edit,
                        is_subtractive,
                        denied_peers,
                        allowed_peers,
                        is_limit_expanded,
                        expanded_limit_service,
                        true,
                        p,
                    ))
                    .child(serve_ports_manage_subrow(ui, service, serve_port_count, true, p))
                    .child(desktop_stream_host_mute_subrow(ui, service, p))
            },
        ))
        .into_element()
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn service_acl_body(
    ui: Ui,
    service: AclService,
    name: &'static str,
    row: ReadSignal<AclServiceSummary>,
    peers: Memo<Vec<PeerChoice>>,
    can_edit: Memo<bool>,
    is_subtractive: Memo<bool>,
    denied_peers: Memo<Vec<PeerChoice>>,
    allowed_peers: Memo<Vec<PeerChoice>>,
    is_limit_expanded: Memo<bool>,
    expanded_limit_service: Signal<Option<AclService>>,
    show_chevron: bool,
    p: UiPalette,
) -> AnyElement {
    when(
        move || is_subtractive.get(),
        move || {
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
                            text("已对同网正式成员自动开启")
                                .text_size(px(11.5))
                                .text_color(p.text_2),
                        )
                        .child(dynamic(move || {
                            let expanded = is_limit_expanded.get();
                            action_button_xs(
                                if expanded {
                                    "收起"
                                } else if show_chevron {
                                    "限制特定设备 ›"
                                } else {
                                    "限制特定设备"
                                },
                                ButtonVariant::Ghost,
                                p,
                                move || {
                                    if expanded {
                                        expanded_limit_service.set(None);
                                    } else {
                                        expanded_limit_service.set(Some(service));
                                    }
                                },
                            )
                        })),
                )
                .child(
                    when(
                        move || denied_peers.with(Vec::is_empty),
                        move || {
                            text("当前无单独限制的设备")
                                .text_size(px(11.5))
                                .text_color(p.text_3)
                                .into_element()
                        },
                    )
                    .otherwise(move || {
                        view()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap(px(6.0))
                            .child(each(
                                denied_peers,
                                |peer| peer.id,
                                move |peer, _| {
                                    let peer_id = peer.with_untracked(|x| x.id);
                                    let peer_name = peer.with_untracked(|x| x.name.clone());
                                    dynamic(move || {
                                        let editable = can_edit.get();
                                        button()
                                            .accessibility_label(Some(SharedString::from(format!(
                                                "恢复允许 {peer_name} 使用{name}"
                                            ))))
                                            .px(px(10.0))
                                            .py(px(4.0))
                                            .rounded_full()
                                            .border_1()
                                            .border_color(p.red_border)
                                            .bg(p.red_soft)
                                            .disabled(!editable)
                                            .on_press(move || {
                                                ui.send(Action::SetLocalServicePeerRule {
                                                    service,
                                                    peer: peer_id,
                                                    allowed: true,
                                                });
                                            })
                                            .child(
                                                text(format!("✕ {peer_name} · 点击恢复"))
                                                    .text_size(px(12.0))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(p.red_ink),
                                            )
                                    })
                                },
                            ))
                            .into_element()
                    }),
                )
                .child(when(
                    move || is_limit_expanded.get(),
                    move || {
                        view()
                            .flex_col()
                            .gap(px(6.0))
                            .pt(px(8.0))
                            .border_t_1()
                            .border_t_color(p.border)
                            .child(
                                text("点击下方同网成员可单独禁止其使用此服务：")
                                    .text_size(px(11.5))
                                    .text_color(p.text_3),
                            )
                            .child(when(
                                move || peers.with(Vec::is_empty),
                                move || {
                                    text("暂无其他成员设备")
                                        .text_size(px(11.5))
                                        .text_color(p.text_3)
                                },
                            ))
                            .child(when(
                                move || {
                                    !peers.with(Vec::is_empty) && allowed_peers.with(Vec::is_empty)
                                },
                                move || {
                                    text("其余同网成员均已在上方单独限制")
                                        .text_size(px(11.5))
                                        .text_color(p.text_3)
                                },
                            ))
                            .child(when(
                                move || !allowed_peers.with(Vec::is_empty),
                                move || {
                                    view()
                                        .flex_row()
                                        .flex_wrap()
                                        .items_center()
                                        .gap(px(6.0))
                                        .child(each(
                                            allowed_peers,
                                            |peer| peer.id,
                                            move |peer, _| {
                                                let peer_id = peer.with_untracked(|x| x.id);
                                                let peer_name =
                                                    peer.with_untracked(|x| x.name.clone());
                                                dynamic(move || {
                                                    let editable = can_edit.get();
                                                    button()
                                                        .accessibility_label(Some(
                                                            SharedString::from(format!(
                                                                "禁止 {peer_name} 使用{name}"
                                                            )),
                                                        ))
                                                        .px(px(10.0))
                                                        .py(px(4.0))
                                                        .rounded_full()
                                                        .border_1()
                                                        .border_color(p.border)
                                                        .bg(p.bg_subtle)
                                                        .disabled(!editable)
                                                        .on_press(move || {
                                                            ui.send(
                                                                Action::SetLocalServicePeerRule {
                                                                    service,
                                                                    peer: peer_id,
                                                                    allowed: false,
                                                                },
                                                            );
                                                        })
                                                        .child(
                                                            text(format!("禁止 {peer_name}"))
                                                                .text_size(px(12.0))
                                                                .text_color(p.text_2),
                                                        )
                                                })
                                            },
                                        ))
                                },
                            ))
                    },
                ))
                .into_element()
        },
    )
    .otherwise(move || {
        view()
            .flex_col()
            .gap(px(8.0))
            .child(
                text(move || {
                    if is_daily_service(service) {
                        "当前为白名单模式，点击下方设备可放行或收回权限："
                    } else {
                        "点击下方设备放行或收回权限："
                    }
                })
                .text_size(px(11.5))
                .text_color(p.text_3),
            )
            .child(
                view()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(6.0))
                    .child(when(
                        move || peers.with(Vec::is_empty),
                        move || {
                            text("暂无其他成员设备")
                                .text_size(px(11.5))
                                .text_color(p.text_3)
                        },
                    ))
                    .child(each(
                        peers,
                        |peer| peer.id,
                        move |peer, _| {
                            let peer_id = peer.with_untracked(|x| x.id);
                            let peer_name = peer.with_untracked(|x| x.name.clone());
                            let peer_state = computed(move || {
                                row.with(|r| {
                                    let allowed = acl_peer_allowed(
                                        r.members_default_allow,
                                        &r.peer_rules,
                                        &peer_id,
                                    );
                                    let subtractive_denied = r.members_default_allow
                                        && r.peer_rules.get(&peer_id) == Some(&false);
                                    (allowed, subtractive_denied)
                                })
                            });
                            dynamic(move || {
                                let (is_allowed, is_denied) = peer_state.get();
                                let editable = can_edit.get();
                                let label = if is_allowed {
                                    format!("✓ {peer_name}")
                                } else if is_denied {
                                    format!("✕ {peer_name} · 已禁止")
                                } else {
                                    peer_name.clone()
                                };
                                button()
                                    .accessibility_label(Some(SharedString::from(if is_allowed {
                                        format!("禁止 {peer_name} 使用{name}")
                                    } else {
                                        format!("放行 {peer_name} 使用{name}")
                                    })))
                                    .px(px(10.0))
                                    .py(px(4.0))
                                    .rounded_full()
                                    .border_1()
                                    .border_color(if is_allowed {
                                        p.accent_border
                                    } else if is_denied {
                                        p.red_border
                                    } else {
                                        p.border
                                    })
                                    .bg(if is_allowed {
                                        p.accent_soft
                                    } else if is_denied {
                                        p.red_soft
                                    } else {
                                        p.bg_subtle
                                    })
                                    .disabled(!editable)
                                    .on_press(move || {
                                        ui.send(Action::SetLocalServicePeerRule {
                                            service,
                                            peer: peer_id,
                                            allowed: !is_allowed,
                                        });
                                    })
                                    .child(
                                        text(label)
                                            .text_size(px(12.0))
                                            .font_weight(if is_allowed || is_denied {
                                                FontWeight::MEDIUM
                                            } else {
                                                FontWeight::NORMAL
                                            })
                                            .text_color(if is_allowed {
                                                p.accent
                                            } else if is_denied {
                                                p.red_ink
                                            } else {
                                                p.text_2
                                            }),
                                    )
                            })
                        },
                    )),
            )
            .into_element()
    })
    .into_element()
}

pub(crate) fn serve_ports_manage_subrow(
    ui: Ui,
    service: AclService,
    serve_port_count: Memo<usize>,
    show_chevron: bool,
    p: UiPalette,
) -> Option<AnyElement> {
    if !matches!(service, AclService::TcpForward | AclService::UdpForward) {
        return None;
    }
    Some(
        view()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .pt(px(8.0))
            .border_t_1()
            .border_t_color(p.border)
            .child(
                tabular_text(move || {
                    let count = serve_port_count.get();
                    format!("当前在「开发」页开放了 {count} 个本地端口")
                })
                .text_size(px(11.5))
                .text_color(p.text_3),
            )
            .child(action_button_xs(
                if show_chevron {
                    "管理开放端口 ›"
                } else {
                    "管理开放端口"
                },
                ButtonVariant::Ghost,
                p,
                move || open_dev_ports(ui),
            ))
            .into_element(),
    )
}

fn virtual_network_inbound_section(
    ui: Ui,
    peers: Memo<Vec<PeerChoice>>,
    live: Memo<bool>,
    p: UiPalette,
) -> AnyElement {
    let state = ui.state;
    let vn_summary = vn_summary_memo(state);
    let vn_enabled = computed(move || vn_summary.with(|t| t.enabled));
    let can_save_local_acl = computed(move || state.with(|s| s.acl_view().can_save(None).is_ok()));

    let row_vn_switch = apple_list_row(p, false)
        .child(
            view()
                .flex_row()
                .flex_1()
                .min_w(px(0.0))
                .items_center()
                .gap(px(10.0))
                .child(
                    view()
                        .size(px(28.0))
                        .flex_shrink_0()
                        .rounded(px(8.0))
                        .bg(p.bg_subtle)
                        .items_center()
                        .justify_center()
                        .child(icon_view(UiIcon::Server, 15.0, p.text_2)),
                )
                .child(
                    view()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.0))
                        .gap(px(2.0))
                        .child(row_title("虚拟私网总开关与本机 VIP", p))
                        .child(
                            text(move || vn_summary.with(vn_status_description))
                                .text_size(px(12.0))
                                .text_color(p.text_2),
                        ),
                ),
        )
        .child(dynamic(move || {
            let summary = vn_summary.get();
            let disabled =
                !live.get() || !summary.loaded || !summary.supported || !summary.can_manage_local;
            let enabled = summary.enabled;
            ios_switch(
                Some(SharedString::from("虚拟私网总开关")),
                move || enabled,
                disabled,
                true,
                move |next| ui.send(Action::SetVirtualNetworkEnabled(next)),
                p,
            )
        }));

    let row_vip_presets = when(vn_enabled, move || {
        view()
            .flex_col()
            .gap(px(8.0))
            .px(px(14.0))
            .py(px(12.0))
            .border_t_1()
            .border_t_color(p.border)
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(row_title("本机 VIP 快捷入站档位", p))
                    .child(dynamic(move || {
                        let summary = vn_summary.get();
                        if !summary.acl_loaded {
                            badge("同步中", Tone::Neutral, p)
                        } else if summary.vip_rule_count == 0 {
                            badge("严格隔离", Tone::Blue, p)
                        } else {
                            with_tabular_nums(badge(
                                format!("{} 条入站规则", summary.vip_rule_count),
                                Tone::Green,
                                p,
                            ))
                        }
                    })),
            )
            .child(
                text(move || vn_summary.with(vn_rules_description))
                    .text_size(px(12.0))
                    .text_color(p.text_2),
            )
            .child(vip_preset_buttons(ui, peers, vn_summary, can_save_local_acl, p))
    });

    let row_jump_mesh_rules = nav_row(
        "细化私网端口与局域网规则",
        Some("前往「私网」管理自定义端口、单设备放行与局域网出口规则"),
        || "私网规则抽屉".to_owned(),
        true,
        move || ui.jump_to_mesh_rules(None),
        p,
    );

    view()
        .flex_col()
        .gap(px(6.0))
        .child(section_block_header("虚拟私网入站（本机 VIP 与局域网出口）", p))
        .child(
            apple_group_card(p)
                .child(row_vn_switch)
                .child(row_vip_presets)
                .child(row_jump_mesh_rules),
        )
        .into_element()
}

pub(crate) fn vn_status_description(s: &VnSummary) -> String {
    if !s.loaded {
        "等待宿主同步虚拟私网状态…".to_owned()
    } else if !s.supported {
        s.unsupported_reason
            .clone()
            .unwrap_or_else(|| "当前宿主不支持虚拟私网".to_owned())
    } else if !s.enabled {
        "未启用虚拟网卡".to_owned()
    } else if let Some(addr) = &s.vip_label {
        format!("已启用 · 本机 VIP：{addr}")
    } else {
        "已启用 · 正在分配本机虚拟 IP".to_owned()
    }
}

pub(crate) fn vn_rules_description(s: &VnSummary) -> String {
    if !s.acl_loaded {
        "正在同步本机私网访问规则…".to_owned()
    } else if s.vip_rule_count == 0 && s.local_site_count == 0 {
        "严格隔离（0 条入站规则）".to_owned()
    } else if s.vip_rule_count == 0 {
        format!(
            "严格隔离（0 条入站规则 · 发布 {} 个局域网出口）",
            s.local_site_count
        )
    } else if s.local_site_count == 0 {
        format!("自定义（已配置 {} 条入站规则）", s.vip_rule_count)
    } else {
        format!(
            "自定义（已配置 {} 条入站规则 · 发布 {} 个局域网出口）",
            s.vip_rule_count, s.local_site_count
        )
    }
}

pub(crate) fn vip_preset_buttons(
    ui: Ui,
    peers: Memo<Vec<PeerChoice>>,
    vn_summary: Memo<VnSummary>,
    can_save_local_acl: Memo<bool>,
    p: UiPalette,
) -> AnyElement {
    dynamic(move || {
        let can_edit = can_save_local_acl.get();
        let has_peers = !peers.with(Vec::is_empty);
        let rule_cnt = vn_summary.with(|t| t.vip_rule_count);
        view()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(6.0))
            .child(
                action_button_xs(
                    "严格隔离（清空入站）",
                    ButtonVariant::Secondary,
                    p,
                    move || clear_local_vip_rules(ui),
                )
                .disabled(!can_edit || rule_cnt == 0),
            )
            .child(
                action_button_xs(
                    "允许成员 Ping + SSH",
                    ButtonVariant::Soft,
                    p,
                    move || allow_peers_ping_ssh(ui, peers),
                )
                .disabled(!can_edit || !has_peers),
            )
            .child(
                action_button_xs(
                    "允许成员全端口访问",
                    ButtonVariant::Secondary,
                    p,
                    move || allow_peers_all_ports(ui, peers),
                )
                .disabled(!can_edit || !has_peers),
            )
    })
}

fn desktop_stream_host_mute_subrow(ui: Ui, service: AclService, p: UiPalette) -> Option<AnyElement> {
    if service != AclService::DesktopStream {
        return None;
    }
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    {
        let mute_enabled = computed(move || ui.state.with(|s| s.desktop_stream.host_mute_enabled()));
        Some(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .pt(px(8.0))
                .border_t_1()
                .border_t_color(p.border)
                .child(
                    view()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.0))
                        .gap(px(1.0))
                        .child(
                            text("别人看我桌面时自动静音本机扬声器")
                                .text_size(px(12.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_1),
                        )
                        .child(
                            text("仅将声音发给观看方，避免本机外放干扰。")
                                .text_size(px(11.5))
                                .text_color(p.text_3),
                        ),
                )
                .child(ios_switch(
                    Some(SharedString::from("别人看我桌面时自动静音本机扬声器")),
                    move || mute_enabled.get(),
                    false,
                    false,
                    move |enabled| {
                        ui.send(Action::DesktopStream(
                            crate::desktop_stream::Action::UpdatePrefs(
                                miocube_types::desktop_stream::ViewerPrefsPatch::HostMuteEnabled(
                                    enabled,
                                ),
                            ),
                        ));
                    },
                    p,
                ))
                .into_element(),
        )
    }
    #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
    {
        let _ = (ui, p);
        None
    }
}

// ---------------------------------------------------------------------------
// Subpage 3: Relay (global transport note + realtime probe + member relay toggle)
// ---------------------------------------------------------------------------

pub(crate) fn netcheck_relay_status_view(state: Signal<Snapshot>, p: UiPalette) -> AnyElement {
    dynamic(move || {
        state.with(|s| match &s.netcheck {
            NetcheckState::Idle => view()
                .flex_col()
                .gap(px(6.0))
                .child(row_title("智能优选公共中继", p))
                .child(
                    text("尚未执行本机网络体检，暂未测得就近中继延迟。")
                        .text_size(px(12.0))
                        .text_color(p.text_2),
                ),
            NetcheckState::Running => view()
                .flex_col()
                .gap(px(6.0))
                .child(row_title("智能优选公共中继", p))
                .child(
                    text("正在探测就近中继节点…")
                        .text_size(px(12.0))
                        .text_color(p.text_2),
                ),
            NetcheckState::Failed(err) => view()
                .flex_col()
                .gap(px(6.0))
                .child(row_title("智能优选公共中继", p))
                .child(inline_note(
                    format!("最近一次中继探测失败：{}", crate::sanitize_diagnostic_text(err)),
                    Tone::Amber,
                    p,
                )),
            NetcheckState::Ready(report) => {
                let mut rows = view()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(row_title("当前中继运行状态", p))
                            .child(badge(
                                netcheck_summary_badge(report),
                                netcheck_summary_tone(report),
                                p,
                            )),
                    );
                if report.relays.is_empty() {
                    rows = rows.child(
                        text("暂未观测到可用中继节点。")
                            .text_size(px(12.0))
                            .text_color(p.text_2),
                    );
                } else {
                    let mut relays: Vec<_> = report.relays.iter().collect();
                    relays.sort_by_key(|r| (r.probe.rtt_ms().is_none(), r.probe.rtt_ms()));
                    for (idx, relay) in relays.into_iter().take(4).enumerate() {
                        let label = sanitize_relay_name(&relay.name, idx);
                        let (metric, tone) = match relay.probe {
                            RelayProbeOutcome::Reachable { rtt_ms } => (
                                if relay.preferred {
                                    format!("{rtt_ms} ms · 优选")
                                } else {
                                    format!("{rtt_ms} ms")
                                },
                                if relay.preferred {
                                    Tone::Green
                                } else {
                                    Tone::Neutral
                                },
                            ),
                            RelayProbeOutcome::TimedOut => ("探测超时".to_owned(), Tone::Amber),
                            RelayProbeOutcome::Unreachable => ("不可达".to_owned(), Tone::Red),
                            RelayProbeOutcome::NotProbed => ("未探测".to_owned(), Tone::Neutral),
                        };
                        rows = rows.child(
                            view()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(8.0))
                                .child(text(label).text_size(px(12.5)).text_color(p.text_1))
                                .child(with_tabular_nums(badge(metric, tone, p))),
                        );
                    }
                }
                rows
            }
        })
    })
}

fn policy_url_eq_canonical(a: &str, b: &str) -> bool {
    a.trim()
        .trim_end_matches('/')
        .eq_ignore_ascii_case(b.trim().trim_end_matches('/'))
}

fn policy_short_host(url: &str) -> String {
    let stripped = url
        .trim()
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or_else(|| url.trim());
    let host_port = stripped
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(stripped)
        .trim();
    if host_port.is_empty() {
        "自定义服务器".to_owned()
    } else {
        host_port.to_owned()
    }
}

fn policy_is_builtin_signaling_url(url: &str) -> bool {
    policy_url_eq_canonical(url, OFFICIAL_IROH_RELAY_URL)
        || policy_url_eq_canonical(url, OFFICIAL_MQTT_SIGNALING_URL)
        || policy_url_eq_canonical(url, OFFICIAL_IRC_SIGNALING_URL)
}

fn policy_is_builtin_observation_url(url: &str) -> bool {
    policy_url_eq_canonical(url, OFFICIAL_HTTPS_OBSERVER_URL)
        || policy_url_eq_canonical(url, OFFICIAL_IROH_RELAY_URL)
        || policy_url_eq_canonical(url, OFFICIAL_CLOUDFLARE_STUN_URL)
}

fn policy_infer_signaling_kind(url: &str) -> SignalingTransportKind {
    let low = url.trim().to_ascii_lowercase();
    if low.starts_with("mqtt://") || low.starts_with("mqtts://") {
        SignalingTransportKind::Mqtt
    } else if low.starts_with("irc://") || low.starts_with("ircs://") {
        SignalingTransportKind::Irc
    } else {
        SignalingTransportKind::IrohRelay
    }
}

fn policy_infer_observation_kind(url: &str) -> ObservationTransportKind {
    let low = url.trim().to_ascii_lowercase();
    if low.starts_with("stun://") {
        ObservationTransportKind::Stun
    } else {
        ObservationTransportKind::HttpsObserve
    }
}

fn policy_custom_node_name(nodes: &[CustomNodeSpec], url: &str) -> String {
    nodes
        .iter()
        .find(|n| policy_url_eq_canonical(&n.url, url))
        .and_then(|n| {
            n.label
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| policy_short_host(url))
}

fn policy_validation_message(err: NetworkPolicyValidationError) -> &'static str {
    match err {
        NetworkPolicyValidationError::AllSignalingDisabled => "至少需保留一条启用的信令通道",
        NetworkPolicyValidationError::TooManyCustomNodes => "自定义服务器数量已超出上限",
        NetworkPolicyValidationError::TooManyRules => "单张策略表的规则数量已超出上限",
        NetworkPolicyValidationError::DuplicateOrEmptyNodeId => "自定义服务器标识不能为空或重复",
        NetworkPolicyValidationError::InvalidNodeUrl => {
            "自定义服务器地址无效（不可包含查询参数或 # 片段）"
        }
        NetworkPolicyValidationError::InvalidRuleUrl => "策略表规则地址无效",
        NetworkPolicyValidationError::EmptyAuthToken => "访问密钥不可为空白字符",
    }
}

fn policy_auth_outcome_view(outcome: Option<RelayAuthProbeOutcome>) -> (&'static str, Tone) {
    match outcome {
        Some(RelayAuthProbeOutcome::Authenticated) => ("鉴权通过", Tone::Green),
        Some(RelayAuthProbeOutcome::OpenNoTokenRequired) => ("开放节点（无需密钥）", Tone::Green),
        Some(RelayAuthProbeOutcome::AuthDenied) => ("密钥被拒绝（鉴权失败）", Tone::Red),
        Some(RelayAuthProbeOutcome::Unreachable) => ("节点不可达", Tone::Red),
        Some(RelayAuthProbeOutcome::NotIrohRelay) => ("非 Iroh 中继节点", Tone::Neutral),
        None => ("探测完成", Tone::Blue),
    }
}

fn policy_remove_rules_for_url(policy: &mut NetworkAccessPolicy, target_url: &str) {
    if !policy_url_eq_canonical(target_url, OFFICIAL_IROH_RELAY_URL) {
        policy.data_relays.retain(|rule| {
            !matches!(
                rule,
                DataRelayRule::ExternalRelay { url, .. } if policy_url_eq_canonical(url, target_url)
            )
        });
    }
    if !policy_is_builtin_signaling_url(target_url) {
        policy.signaling.retain(|rule| {
            !rule
                .url
                .as_deref()
                .is_some_and(|url| policy_url_eq_canonical(url, target_url))
        });
    }
    if !policy_is_builtin_observation_url(target_url) {
        policy
            .observation
            .retain(|rule| !policy_url_eq_canonical(&rule.url, target_url));
    }
}

fn policy_sync_custom_node_rules(
    policy: &mut NetworkAccessPolicy,
    old_url: Option<&str>,
    new_url: &str,
    caps: &BTreeSet<CustomNodeCapability>,
) {
    if let Some(prev) = old_url
        && !policy_url_eq_canonical(prev, new_url)
    {
        policy_remove_rules_for_url(policy, prev);
    }

    if caps.contains(&CustomNodeCapability::DataRelay) {
        let exists = policy.data_relays.iter().any(|rule| {
            matches!(
                rule,
                DataRelayRule::ExternalRelay { url, .. } if policy_url_eq_canonical(url, new_url)
            )
        });
        if !exists {
            let insert_at = policy
                .data_relays
                .iter()
                .take_while(|rule| matches!(rule, DataRelayRule::PreferredPeer { .. }))
                .count();
            policy.data_relays.insert(
                insert_at,
                DataRelayRule::ExternalRelay {
                    url: new_url.to_owned(),
                    enabled: true,
                },
            );
        }
    } else if !policy_url_eq_canonical(new_url, OFFICIAL_IROH_RELAY_URL) {
        policy.data_relays.retain(|rule| {
            !matches!(
                rule,
                DataRelayRule::ExternalRelay { url, .. } if policy_url_eq_canonical(url, new_url)
            )
        });
    }

    if caps.contains(&CustomNodeCapability::Signaling) {
        let kind = policy_infer_signaling_kind(new_url);
        if let Some(rule) = policy.signaling.iter_mut().find(|rule| {
            rule.url
                .as_deref()
                .is_some_and(|url| policy_url_eq_canonical(url, new_url))
        }) {
            rule.kind = kind;
        } else {
            policy.signaling.insert(
                0,
                SignalingRule {
                    kind,
                    url: Some(new_url.to_owned()),
                    enabled: true,
                },
            );
        }
    } else if !policy_is_builtin_signaling_url(new_url) {
        policy.signaling.retain(|rule| {
            !rule
                .url
                .as_deref()
                .is_some_and(|url| policy_url_eq_canonical(url, new_url))
        });
    }

    if caps.contains(&CustomNodeCapability::Observation) {
        let kind = policy_infer_observation_kind(new_url);
        if let Some(rule) = policy
            .observation
            .iter_mut()
            .find(|rule| policy_url_eq_canonical(&rule.url, new_url))
        {
            rule.kind = kind;
        } else {
            policy.observation.insert(
                0,
                ObservationRule {
                    kind,
                    url: new_url.to_owned(),
                    enabled: true,
                },
            );
        }
    } else if !policy_is_builtin_observation_url(new_url) {
        policy
            .observation
            .retain(|rule| !policy_url_eq_canonical(&rule.url, new_url));
    }
}

fn policy_remove_custom_node(policy: &mut NetworkAccessPolicy, node_id: &str) {
    let removed_url = policy
        .custom_nodes
        .iter()
        .find(|n| n.id == node_id)
        .map(|n| n.url.clone());
    policy.custom_nodes.retain(|n| n.id != node_id);
    if let Some(url) = removed_url {
        let still_ref = policy
            .custom_nodes
            .iter()
            .any(|n| policy_url_eq_canonical(&n.url, &url));
        if !still_ref {
            policy_remove_rules_for_url(policy, &url);
        }
    }
}

fn policy_next_node_id(nodes: &[CustomNodeSpec]) -> String {
    let mut seq = 1usize;
    loop {
        let candidate = format!("node-{seq}");
        if !nodes.iter().any(|n| n.id == candidate) {
            return candidate;
        }
        seq += 1;
    }
}

fn policy_move_item<T>(items: &mut [T], idx: usize, delta: isize) {
    let target = idx as isize + delta;
    if target >= 0 && (target as usize) < items.len() {
        items.swap(idx, target as usize);
    }
}

fn policy_reorder_buttons(
    idx: usize,
    len: usize,
    on_up: impl Fn() + 'static,
    on_down: impl Fn() + 'static,
    p: UiPalette,
) -> Option<View> {
    if len < 2 {
        return None;
    }
    let up_disabled = idx == 0;
    let down_disabled = idx + 1 >= len;
    let mk = |glyph: &'static str, a11y: &'static str, disabled: bool, f: Rc<dyn Fn()>| {
        button()
            .accessibility_label(Some(SharedString::from(a11y)))
            .disabled(disabled)
            .disabled_style(|s| s.opacity(0.35))
            .size(px(24.0))
            .rounded(px(6.0))
            .bg(p.bg_subtle)
            .border_1()
            .border_color(p.border)
            .items_center()
            .justify_center()
            .when(!disabled, |b| b.hover(move |s| s.bg(p.bg_hover)))
            .on_press(move || {
                if !disabled {
                    f();
                }
            })
            .child(
                text(glyph)
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.text_1),
            )
    };
    Some(
        view()
            .flex_row()
            .flex_shrink_0()
            .items_center()
            .gap(px(4.0))
            .child(mk("↑", "上移优先级", up_disabled, Rc::new(on_up)))
            .child(mk("↓", "下移优先级", down_disabled, Rc::new(on_down))),
    )
}

/// High-contrast bordered toggle switch using `p.switch_off_border` for clear off-state edges.
fn policy_switch(
    label: impl Into<String>,
    enabled: bool,
    disabled: bool,
    on_toggle: impl Fn(bool) + 'static,
    p: UiPalette,
) -> AnyElement {
    let a11y = SharedString::from(label.into());
    button()
        .accessibility_label(Some(a11y))
        .disabled(disabled)
        .disabled_style(|s| s.opacity(0.45))
        .w(px(40.0))
        .h(px(22.0))
        .px(px(2.0))
        .rounded_full()
        .flex_row()
        .items_center()
        .border_1()
        .border_color(if enabled {
            p.accent
        } else {
            p.switch_off_border
        })
        .bg(if enabled { p.accent } else { p.bg_subtle })
        .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
        .on_press(move || {
            if !disabled {
                on_toggle(!enabled);
            }
        })
        .child(
            view()
                .size(px(16.0))
                .rounded_full()
                .bg(if enabled { p.on_accent } else { p.text_2 })
                .ml(px(if enabled { 18.0 } else { 0.0 })),
        )
        .into_element()
}

fn relay_page(ui: Ui, p: UiPalette) -> AnyElement {
    let state = ui.state;
    let committed_dto = computed(move || state.with(|s| s.effective_network_policy()));
    let editable_by_local = computed(move || committed_dto.with(|d| d.editable_by_local));
    let draft = signal(state.with_untracked(|s| s.editable_network_policy()));
    let last_synced_dto = signal(state.with_untracked(|s| s.effective_network_policy()));
    let save_guard = signal(crate::PolicySaveGuard::default());
    let save_error: Signal<Option<String>> = signal(None);
    let saved_token_ids: Signal<BTreeSet<String>> = signal(state.with_untracked(|s| {
        s.effective_network_policy()
            .custom_nodes
            .into_iter()
            .filter(|n| n.has_auth_token)
            .map(|n| n.id)
            .collect()
    }));

    let is_dirty = computed(move || {
        let current = draft.get();
        let baseline = state.with(|s| s.editable_network_policy());
        current != baseline
    });
    effect(move || {
        ui.net_policy_dirty.set(is_dirty.get());
    });
    cleanup(move || ui.net_policy_dirty.set(false));

    effect(move || {
        let next = committed_dto.get();
        let latest_err = state.with(|s| {
            s.last_error
                .as_ref()
                .or(s.service_last_error.as_ref())
                .map(|e| (format!("{}:{}", e.seq, e.text), e.text.clone()))
        });
        let mut guard = save_guard.get_untracked();
        let mut committed_now = false;
        let mut failed_now = false;
        if guard.in_flight {
            if guard.committed(next.revision) {
                committed_now = true;
                save_guard.set(guard);
            } else if guard.failed(latest_err.as_ref().map(|(key, _)| key.as_str())) {
                failed_now = true;
                save_guard.set(guard);
            }
        }
        if committed_now {
            last_synced_dto.set(next.clone());
            saved_token_ids.set(
                next.custom_nodes
                    .iter()
                    .filter(|n| n.has_auth_token)
                    .map(|n| n.id.clone())
                    .collect(),
            );
            // Refresh draft from committed baseline so redacted `auth_token` fields clear `is_dirty`.
            draft.set(state.with_untracked(|s| s.editable_network_policy()));
            save_error.set(None);
            return;
        }
        if failed_now {
            if let Some((_, err)) = latest_err {
                save_error.set(Some(crate::sanitize_diagnostic_text(&err)));
            }
            return;
        }
        let in_flight = save_guard.with_untracked(|g| g.in_flight);
        if !in_flight && !is_dirty.get_untracked() && next != last_synced_dto.get_untracked() {
            last_synced_dto.set(next.clone());
            saved_token_ids.set(
                next.custom_nodes
                    .iter()
                    .filter(|n| n.has_auth_token)
                    .map(|n| n.id.clone())
                    .collect(),
            );
            draft.set(state.with_untracked(|s| s.editable_network_policy()));
        }
    });

    let validation = computed(move || draft.with(NetworkAccessPolicy::validate));
    let all_relays_disabled = computed(move || {
        draft.with(|pol| !pol.data_relays.iter().any(DataRelayRule::is_enabled))
    });
    let all_signaling_disabled = computed(move || {
        draft.with(|pol| !pol.signaling.iter().any(|rule| rule.enabled))
    });
    let all_observation_disabled = computed(move || {
        draft.with(|pol| !pol.observation.iter().any(|rule| rule.enabled))
    });

    // Inline Add / Edit Custom Server panel state (no nested modal, strict probe-gated save)
    let node_form_open = signal(false);
    let node_editing_id = signal(None::<String>);
    let node_has_existing_token = signal(false);
    let node_url_input = signal(String::new());
    let node_token_input = secret_signal();
    let node_label_input = signal(String::new());
    let node_form_notice = signal(None::<(Tone, String)>);

    let close_node_form = move || {
        node_form_open.set(false);
        node_editing_id.set(None);
        node_has_existing_token.set(false);
        node_token_input.set(LocalApiSecret::default());
        node_form_notice.set(None);
        ui.send(Action::ClearCustomNodeProbe);
    };

    let open_add_node_form = move || {
        node_editing_id.set(None);
        node_has_existing_token.set(false);
        node_url_input.set(String::new());
        node_token_input.set(LocalApiSecret::default());
        node_label_input.set(String::new());
        node_form_notice.set(None);
        ui.send(Action::ClearCustomNodeProbe);
        node_form_open.set(true);
    };

    let open_edit_node_form = move |spec: CustomNodeSpec, has_token: bool| {
        node_editing_id.set(Some(spec.id));
        node_has_existing_token.set(has_token);
        node_url_input.set(spec.url);
        node_token_input.set(LocalApiSecret::default());
        node_label_input.set(spec.label.unwrap_or_default());
        node_form_notice.set(None);
        ui.send(Action::ClearCustomNodeProbe);
        node_form_open.set(true);
    };

    let peers = peers_memo(state);

    // 1. Policy commit bar / read-only authority note
    let policy_header_card = dynamic(move || {
        let editable = editable_by_local.get();
        if editable {
            let dirty = is_dirty.get();
            let in_flight = save_guard.with(|g| g.in_flight);
            let val = validation.get();
            let can_save = val.is_ok() && !in_flight;
            let rev = committed_dto.with(|d| d.revision);
            let err_banner = save_error.get();
            view()
                .flex_col()
                .gap(px(8.0))
                .child(
                    apple_group_card(p).child(
                        view()
                            .flex_col()
                            .gap(px(10.0))
                            .p(px(14.0))
                            .child(
                                view()
                                    .flex_row()
                                    .flex_wrap()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(8.0))
                                    .child(
                                        view()
                                            .flex_row()
                                            .flex_wrap()
                                            .items_center()
                                            .gap(px(6.0))
                                            .child(row_title("团队接入策略", p))
                                            .child(badge("创始设备可编辑", Tone::Blue, p))
                                            .child(dirty.then(|| badge("有未保存更改", Tone::Amber, p))),
                                    )
                                    .child((rev > 0).then(|| {
                                        tabular_text(format!("v{rev}"))
                                            .text_size(px(11.5))
                                            .text_color(p.text_3)
                                    })),
                            )
                            .child(
                                text("始终优先建立端到端加密 P2P 直连；受限时按下方三张有序表依次回落。")
                                    .text_size(px(12.0))
                                    .text_color(p.text_2),
                            )
                            .child(
                                button_row()
                                    .justify_end()
                                    .child(
                                        action_button_xs(
                                            "恢复默认",
                                            ButtonVariant::Secondary,
                                            p,
                                            move || {
                                                if save_guard.with_untracked(|g| g.in_flight) {
                                                    return;
                                                }
                                                draft.set(NetworkAccessPolicy::default_official());
                                                saved_token_ids.set(BTreeSet::new());
                                                save_error.set(None);
                                            },
                                        )
                                        .disabled(in_flight),
                                    )
                                    .child(
                                        action_button_sm(
                                            if in_flight { "保存中…" } else { "保存策略" },
                                            ButtonVariant::Primary,
                                            p,
                                            move || {
                                                if save_guard.with_untracked(|g| g.in_flight) {
                                                    return;
                                                }
                                                let current = draft.get_untracked();
                                                if current.validate().is_ok() {
                                                    let rev = committed_dto
                                                        .with_untracked(|d| d.revision);
                                                    let cur_err = state.with_untracked(|s| {
                                                        s.last_error
                                                            .as_ref()
                                                            .or(s.service_last_error.as_ref())
                                                            .map(|e| format!("{}:{}", e.seq, e.text))
                                                    });
                                                    save_error.set(None);
                                                    save_guard.update(|g| g.begin(rev, cur_err));
                                                    ui.send(Action::SaveNetworkPolicy {
                                                        policy: current,
                                                        confirmation: None,
                                                    });
                                                }
                                            },
                                        )
                                        .disabled(!can_save),
                                    ),
                            ),
                    ),
                )
                .child(val.err().map(|err| inline_note(policy_validation_message(err), Tone::Red, p)))
                .child(err_banner.map(|err| inline_note(err, Tone::Red, p)))
                .into_element()
        } else {
            inline_note(
                "仅创始设备可修改团队接入策略。当前展示已同步的策略，下方本机网络选项仍可独立调整。",
                Tone::Blue,
                p,
            )
            .into_element()
        }
    });

    // 2. Custom Servers (strictly probe-gated add/edit; empty token on edit uses saved secret)
    let custom_servers_section = view()
        .flex_col()
        .gap(px(6.0))
        .child(section_block_header("自定义服务器", p))
        .child(dynamic(move || {
            let editable = editable_by_local.get();
            let nodes = draft.with(|pol| pol.custom_nodes.clone());
            let token_ids = saved_token_ids.get();
            let form_open = node_form_open.get();

            let mut card = apple_group_card(p).child(
                apple_list_row(p, false)
                    .child(
                        view()
                            .flex_col()
                            .flex_1()
                            .min_w(px(0.0))
                            .gap(px(2.0))
                            .child(row_title("自建节点列表", p))
                            .child(
                                tabular_text(if nodes.is_empty() {
                                    "尚未添加自定义服务器，探测能力通过后自动加入对应优先级表。".to_owned()
                                } else {
                                    format!("已配置 {} 台自定义服务器（密钥已脱敏保存）。", nodes.len())
                                })
                                .text_size(px(11.5))
                                .text_color(p.text_2),
                            ),
                    )
                    .child(editable.then(|| {
                        action_button_xs(
                            if form_open { "收起" } else { "+ 添加服务器" },
                            if form_open {
                                ButtonVariant::Ghost
                            } else {
                                ButtonVariant::Secondary
                            },
                            p,
                            move || {
                                if form_open {
                                    close_node_form();
                                } else {
                                    open_add_node_form();
                                }
                            },
                        )
                    })),
            );

            for node in nodes {
                let has_token = node.auth_token.is_some() || token_ids.contains(&node.id);
                let display = node
                    .label
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| policy_short_host(&node.url));
                let mut chips = view().flex_row().flex_wrap().items_center().gap(px(4.0));
                if has_token {
                    chips = chips.child(badge("已配置密钥", Tone::Blue, p));
                }
                if node.capabilities.contains(&CustomNodeCapability::DataRelay) {
                    chips = chips.child(badge("数据中继", Tone::Neutral, p));
                }
                if node.capabilities.contains(&CustomNodeCapability::Signaling) {
                    chips = chips.child(badge("信令", Tone::Neutral, p));
                }
                if node
                    .capabilities
                    .contains(&CustomNodeCapability::Observation)
                {
                    chips = chips.child(badge("地址观测", Tone::Neutral, p));
                }

                let edit_spec = node.clone();
                let remove_id = node.id.clone();
                card = card.child(
                    apple_list_row(p, true)
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(3.0))
                                .child(
                                    view()
                                        .flex_row()
                                        .flex_wrap()
                                        .items_center()
                                        .gap(px(6.0))
                                        .child(
                                            text(display)
                                                .text_size(px(13.0))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(p.text_1),
                                        )
                                        .child(chips),
                                )
                                .child(
                                    text(node.url.clone())
                                        .font_family("Consolas, monospace")
                                        .text_size(px(11.0))
                                        .text_color(p.text_3),
                                ),
                        )
                        .child(editable.then(|| {
                            button_row()
                                .child(action_button_xs(
                                    "编辑",
                                    ButtonVariant::Secondary,
                                    p,
                                    move || open_edit_node_form(edit_spec.clone(), has_token),
                                ))
                                .child(action_button_xs(
                                    "移除",
                                    ButtonVariant::Ghost,
                                    p,
                                    move || {
                                        let id = remove_id.clone();
                                        draft.update(|pol| policy_remove_custom_node(pol, &id));
                                        saved_token_ids.update(|ids| {
                                            ids.remove(&id);
                                        });
                                    },
                                ))
                        })),
                );
            }

            if editable && form_open {
                let is_edit = node_editing_id.with_untracked(Option::is_some);
                let has_existing_tok = node_has_existing_token.get_untracked();
                let probe_box = dynamic(move || {
                    let probe = state.with(|s| s.custom_node_probe.clone());
                    match probe {
                        CustomNodeProbeUiState::Idle => Some(
                            text("填写地址后请先点击「探测节点能力」，探测通过后即可保存。")
                                .text_size(px(11.5))
                                .text_color(p.text_3)
                                .into_element(),
                        ),
                        CustomNodeProbeUiState::Probing { url } => Some(
                            inline_note(format!("正在探测 {url} 的节点能力…"), Tone::Blue, p)
                                .into_element(),
                        ),
                        CustomNodeProbeUiState::Failed(err) => Some(
                            inline_note(crate::sanitize_diagnostic_text(&err), Tone::Red, p)
                                .into_element(),
                        ),
                        CustomNodeProbeUiState::Ready(res) => {
                            let (auth_lbl, auth_tone) = policy_auth_outcome_view(res.relay_auth);
                            let mut caps_row =
                                view().flex_row().flex_wrap().items_center().gap(px(6.0));
                            for (cap, cap_lbl) in [
                                (CustomNodeCapability::DataRelay, "数据中继"),
                                (CustomNodeCapability::Signaling, "信令"),
                                (CustomNodeCapability::Observation, "地址观测"),
                            ] {
                                let ok = res.detected_capabilities.contains(&cap);
                                caps_row = caps_row.child(badge(
                                    if ok {
                                        format!("✓ {cap_lbl}")
                                    } else {
                                        format!("— {cap_lbl}")
                                    },
                                    if ok { Tone::Green } else { Tone::Neutral },
                                    p,
                                ));
                            }
                            Some(
                                view()
                                    .flex_col()
                                    .gap(px(6.0))
                                    .p(px(10.0))
                                    .rounded(px(8.0))
                                    .bg(p.bg_elevated)
                                    .border_1()
                                    .border_color(p.border)
                                    .child(
                                        view()
                                            .flex_row()
                                            .flex_wrap()
                                            .items_center()
                                            .gap(px(6.0))
                                            .child(badge(auth_lbl, auth_tone, p))
                                            .child(res.rtt_ms.map(|rtt| {
                                                with_tabular_nums(badge(
                                                    format!("{rtt} ms"),
                                                    Tone::Neutral,
                                                    p,
                                                ))
                                            })),
                                    )
                                    .child(caps_row)
                                    .into_element(),
                            )
                        }
                    }
                });

                card = card.child(
                    view()
                        .flex_col()
                        .gap(px(10.0))
                        .p(px(14.0))
                        .bg(p.bg_well)
                        .border_t_1()
                        .border_t_color(p.border)
                        .child(row_title(
                            if is_edit {
                                "编辑自定义服务器"
                            } else {
                                "添加自定义服务器"
                            },
                            p,
                        ))
                        .child(
                            style_input(input(), p)
                                .label("服务器地址")
                                .placeholder("https://、mqtts://、ircs:// 或 stun://（自动拆分 ?token=）")
                                .value(move || node_url_input.get())
                                .on_change(move |value: &str| {
                                    if value.contains('?')
                                        && let Ok((clean_url, Some(extracted))) =
                                            split_url_and_token(value)
                                    {
                                        node_url_input.set(clean_url);
                                        node_token_input.set(extracted);
                                        node_form_notice.set(Some((
                                            Tone::Blue,
                                            "已自动将 ?token= 拆分至访问密钥栏。".to_owned(),
                                        )));
                                    } else {
                                        node_url_input.set(value.to_owned());
                                        node_form_notice.set(None);
                                    }
                                }),
                        )
                        .child(
                            style_input(input(), p)
                                .label("访问密钥")
                                .masked(true)
                                .placeholder(if has_existing_tok {
                                    "已配置密钥，留空自动复用已保存密钥"
                                } else {
                                    "访问密钥（选填）"
                                })
                                .value(move || node_token_input.with(|v| v.as_str().to_owned()))
                                .on_change(move |v: &str| {
                                    node_token_input.set(v.to_owned().into());
                                }),
                        )
                        .child(
                            style_input(input(), p)
                                .label("显示名称")
                                .placeholder("显示名称（选填，默认使用域名）")
                                .value(move || node_label_input.get())
                                .on_change(move |v: &str| node_label_input.set(v.to_owned())),
                        )
                        .child(probe_box)
                        .child(dynamic(move || {
                            node_form_notice
                                .get()
                                .map(|(tone, msg)| inline_note(msg, tone, p))
                        }))
                        .child(
                            button_row()
                                .justify_between()
                                .child(dynamic(move || {
                                    let probing = state.with(|s| {
                                        matches!(
                                            s.custom_node_probe,
                                            CustomNodeProbeUiState::Probing { .. }
                                        )
                                    });
                                    action_button_sm(
                                        if probing { "探测中…" } else { "探测节点能力" },
                                        ButtonVariant::Secondary,
                                        p,
                                        move || {
                                            if state.with_untracked(|s| {
                                                matches!(
                                                    s.custom_node_probe,
                                                    CustomNodeProbeUiState::Probing { .. }
                                                )
                                            }) {
                                                return;
                                            }
                                            let raw = node_url_input.get_untracked();
                                            if raw.trim().is_empty() {
                                                node_form_notice.set(Some((
                                                    Tone::Red,
                                                    "请先输入服务器地址".to_owned(),
                                                )));
                                                return;
                                            }
                                            match split_url_and_token(&raw) {
                                                Ok((clean_url, url_tok)) => {
                                                    let editing_id =
                                                        node_editing_id.get_untracked();
                                                    let is_dup = draft.with_untracked(|pol| {
                                                        pol.custom_nodes.iter().any(|n| {
                                                            editing_id.as_deref()
                                                                != Some(n.id.as_str())
                                                                && policy_url_eq_canonical(
                                                                    &n.url,
                                                                    &clean_url,
                                                                )
                                                        })
                                                    });
                                                    if is_dup {
                                                        node_form_notice.set(Some((
                                                            Tone::Red,
                                                            "该服务器地址已存在，请直接编辑原节点或更换地址"
                                                                .to_owned(),
                                                        )));
                                                        return;
                                                    }
                                                    if let Some(tok) = url_tok {
                                                        node_url_input.set(clean_url.clone());
                                                        node_token_input.set(tok);
                                                    }
                                                    // Empty token on saved server passes `None` so backend
                                                    // backfills the saved secret automatically.
                                                    let token_opt =
                                                        node_token_input.with_untracked(|t| {
                                                            let trimmed = t.as_str().trim();
                                                            (!trimmed.is_empty())
                                                                .then(|| trimmed.to_owned())
                                                        });
                                                    node_form_notice.set(None);
                                                    ui.send(Action::ProbeCustomNode {
                                                        url: clean_url,
                                                        auth_token: token_opt,
                                                    });
                                                }
                                                Err(err) => {
                                                    node_form_notice.set(Some((Tone::Red, err)));
                                                }
                                            }
                                        },
                                    )
                                    .disabled(probing)
                                }))
                                .child(
                                    button_row()
                                        .child(action_button_sm(
                                            "取消",
                                            ButtonVariant::Ghost,
                                            p,
                                            move || close_node_form(),
                                        ))
                                        .child(dynamic(move || {
                                            let probe = state.with(|s| s.custom_node_probe.clone());
                                            let current_url = node_url_input.get();
                                            let token_blank = node_token_input
                                                .with(|t| t.as_str().trim().is_empty());
                                            let editing_id = node_editing_id.get();
                                            let passed_caps = match &probe {
                                                CustomNodeProbeUiState::Ready(res)
                                                    if policy_url_eq_canonical(
                                                        &res.canonical_url,
                                                        &current_url,
                                                    ) && !res.detected_capabilities.is_empty()
                                                        && !matches!(
                                                            res.relay_auth,
                                                            Some(
                                                                RelayAuthProbeOutcome::AuthDenied
                                                                    | RelayAuthProbeOutcome::Unreachable
                                                            )
                                                        ) =>
                                                {
                                                    Some(res.detected_capabilities.clone())
                                                }
                                                _ => None,
                                            };
                                            // Alias-only edit (same canonical URL and no new token) saves without re-probing.
                                            let alias_only_caps = if passed_caps.is_none()
                                                && token_blank
                                            {
                                                editing_id.as_deref().and_then(|id| {
                                                    let (clean, inline_tok) =
                                                        split_url_and_token(&current_url).ok()?;
                                                    if inline_tok.is_some() {
                                                        return None;
                                                    }
                                                    draft.with(|pol| {
                                                        pol.custom_nodes
                                                            .iter()
                                                            .find(|n| n.id == id)
                                                            .filter(|n| {
                                                                policy_url_eq_canonical(
                                                                    &n.url,
                                                                    &clean,
                                                                ) && !n.capabilities.is_empty()
                                                            })
                                                            .map(|n| n.capabilities.clone())
                                                    })
                                                })
                                            } else {
                                                None
                                            };
                                            let effective_caps = passed_caps.or(alias_only_caps);
                                            let can_commit = effective_caps.is_some();
                                            action_button_sm(
                                                if is_edit { "保存服务器" } else { "添加服务器" },
                                                ButtonVariant::Primary,
                                                p,
                                                move || {
                                                    let Some(caps) = effective_caps.clone() else {
                                                        return;
                                                    };
                                                    let raw_url = node_url_input.get_untracked();
                                                    if raw_url.trim().is_empty() {
                                                        node_form_notice.set(Some((
                                                            Tone::Red,
                                                            "请先输入服务器地址".to_owned(),
                                                        )));
                                                        return;
                                                    }
                                                    let (clean_url, url_tok) =
                                                        match split_url_and_token(&raw_url) {
                                                            Ok(pair) => pair,
                                                            Err(err) => {
                                                                node_form_notice
                                                                    .set(Some((Tone::Red, err)));
                                                                return;
                                                            }
                                                        };
                                                    let editing_id =
                                                        node_editing_id.get_untracked();
                                                    let is_dup = draft.with_untracked(|pol| {
                                                        pol.custom_nodes.iter().any(|n| {
                                                            editing_id.as_deref()
                                                                != Some(n.id.as_str())
                                                                && policy_url_eq_canonical(
                                                                    &n.url,
                                                                    &clean_url,
                                                                )
                                                        })
                                                    });
                                                    if is_dup {
                                                        node_form_notice.set(Some((
                                                            Tone::Red,
                                                            "该服务器地址已存在，请直接编辑原节点或更换地址"
                                                                .to_owned(),
                                                        )));
                                                        return;
                                                    }
                                                    let auth_token = url_tok.or_else(|| {
                                                        node_token_input.with_untracked(|t| {
                                                            let trimmed = t.as_str().trim();
                                                            (!trimmed.is_empty()).then(|| {
                                                                LocalApiSecret::from(
                                                                    trimmed.to_owned(),
                                                                )
                                                            })
                                                        })
                                                    });
                                                    let label = {
                                                        let trimmed = node_label_input
                                                            .get_untracked()
                                                            .trim()
                                                            .to_owned();
                                                        (!trimmed.is_empty()).then_some(trimmed)
                                                    };
                                                    let has_new_token = auth_token.is_some();
                                                    let mut saved_id = String::new();
                                                    draft.update(|pol| {
                                                        if let Some(id) = editing_id.clone() {
                                                            saved_id = id.clone();
                                                            let old_url = pol
                                                                .custom_nodes
                                                                .iter()
                                                                .find(|n| n.id == id)
                                                                .map(|n| n.url.clone());
                                                            if let Some(existing) = pol
                                                                .custom_nodes
                                                                .iter_mut()
                                                                .find(|n| n.id == id)
                                                            {
                                                                existing.url = clean_url.clone();
                                                                existing.label = label.clone();
                                                                if let Some(tok) = auth_token {
                                                                    existing.auth_token =
                                                                        Some(tok);
                                                                }
                                                                existing.capabilities =
                                                                    caps.clone();
                                                            }
                                                            policy_sync_custom_node_rules(
                                                                pol,
                                                                old_url.as_deref(),
                                                                &clean_url,
                                                                &caps,
                                                            );
                                                        } else {
                                                            let id = policy_next_node_id(
                                                                &pol.custom_nodes,
                                                            );
                                                            saved_id = id.clone();
                                                            pol.custom_nodes.push(CustomNodeSpec {
                                                                id,
                                                                url: clean_url.clone(),
                                                                label: label.clone(),
                                                                auth_token,
                                                                capabilities: caps.clone(),
                                                            });
                                                            policy_sync_custom_node_rules(
                                                                pol,
                                                                None,
                                                                &clean_url,
                                                                &caps,
                                                            );
                                                        }
                                                    });
                                                    if has_new_token && !saved_id.is_empty() {
                                                        saved_token_ids.update(|ids| {
                                                            ids.insert(saved_id);
                                                        });
                                                    }
                                                    close_node_form();
                                                },
                                            )
                                            .disabled(!can_commit)
                                        })),
                                ),
                        ),
                );
            }
            card.into_element()
        }));

    // 3. Ordered Priority Table 1: Data Relays (`数据中继`)
    let data_relays_section = view()
        .flex_col()
        .gap(px(6.0))
        .child(section_block_header("数据中继优先级", p))
        .child(dynamic(move || {
            let editable = editable_by_local.get();
            let pol = draft.get();
            let all_peers = peers.get();
            let len = pol.data_relays.len();
            let mut card = apple_group_card(p);
            for (idx, rule) in pol.data_relays.iter().enumerate() {
                let enabled = rule.is_enabled();
                let (title, tag, subtitle) = match rule {
                    DataRelayRule::PreferredPeer { peer, .. } => {
                        let peer_name = all_peers
                            .iter()
                            .find(|cand| {
                                VerifyingKeyId::from_bytes(*cand.id.as_bytes()) == *peer
                            })
                            .map(|cand| cand.name.clone())
                            .unwrap_or_else(|| crate::short_id(&peer.to_string()).to_owned());
                        (
                            peer_name,
                            ("优先中继", Tone::Blue),
                            "指定正式成员优先协助中继".to_owned(),
                        )
                    }
                    DataRelayRule::MemberOpportunistic { .. } => (
                        "成员协助中继".to_owned(),
                        ("内置", Tone::Neutral),
                        "通过其他在线正式成员自动中继，不经外部服务器".to_owned(),
                    ),
                    DataRelayRule::ExternalRelay { url, .. } => {
                        if policy_url_eq_canonical(url, OFFICIAL_IROH_RELAY_URL) {
                            (
                                "relay.n0.iroh.link".to_owned(),
                                ("Iroh 官方节点", Tone::Neutral),
                                "HTTPS 端到端加密中继".to_owned(),
                            )
                        } else {
                            (
                                policy_custom_node_name(&pol.custom_nodes, url),
                                ("自定义", Tone::Blue),
                                url.clone(),
                            )
                        }
                    }
                };
                let a11y = format!("启用数据中继 {title}");
                let mut trailing = view()
                    .flex_row()
                    .flex_shrink_0()
                    .items_center()
                    .gap(px(8.0));
                if editable {
                    trailing = trailing
                        .child(policy_reorder_buttons(
                            idx,
                            len,
                            move || draft.update(|pol| policy_move_item(&mut pol.data_relays, idx, -1)),
                            move || draft.update(|pol| policy_move_item(&mut pol.data_relays, idx, 1)),
                            p,
                        ))
                        .child(policy_switch(
                            a11y,
                            enabled,
                            false,
                            move |next| {
                                draft.update(|pol| {
                                    if let Some(entry) = pol.data_relays.get_mut(idx) {
                                        match entry {
                                            DataRelayRule::PreferredPeer { enabled, .. }
                                            | DataRelayRule::ExternalRelay { enabled, .. }
                                            | DataRelayRule::MemberOpportunistic { enabled } => {
                                                *enabled = next;
                                            }
                                        }
                                    }
                                });
                            },
                            p,
                        ));
                } else {
                    trailing = trailing.child(
                        text(if enabled { "已启用" } else { "已停用" })
                            .text_size(px(12.0))
                            .text_color(p.text_3),
                    );
                }

                card = card.child(
                    apple_list_row(p, idx > 0)
                        .when(!enabled, |r| r.opacity(0.68))
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(
                                    view()
                                        .flex_row()
                                        .flex_wrap()
                                        .items_center()
                                        .gap(px(6.0))
                                        .child(
                                            text(title)
                                                .text_size(px(13.0))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(p.text_1),
                                        )
                                        .child(badge(tag.0, tag.1, p)),
                                )
                                .child(
                                    text(subtitle)
                                        .text_size(px(11.5))
                                        .text_color(p.text_2),
                                ),
                        )
                        .child(trailing),
                );
            }
            card.into_element()
        }))
        .child(when(
            move || all_relays_disabled.get(),
            move || {
                inline_note(
                    "已关闭所有数据中继（仅直连模式），严格 NAT 网络下可能无法连通。",
                    Tone::Amber,
                    p,
                )
            },
        ));

    // 4. Ordered Priority Table 2: Signaling (`信令与发现`)
    let signaling_section = view()
        .flex_col()
        .gap(px(6.0))
        .child(section_block_header("信令与发现优先级", p))
        .child(dynamic(move || {
            let editable = editable_by_local.get();
            let pol = draft.get();
            let len = pol.signaling.len();
            let mut card = apple_group_card(p);
            for (idx, rule) in pol.signaling.iter().enumerate() {
                let enabled = rule.enabled;
                let (title, tag, subtitle) = match rule.kind {
                    SignalingTransportKind::MemberRelay => (
                        "成员中继信令".to_owned(),
                        ("内置", Tone::Neutral),
                        "经由在线正式成员交换打洞信令".to_owned(),
                    ),
                    SignalingTransportKind::IrohRelay => {
                        let url = rule.url.as_deref().unwrap_or(OFFICIAL_IROH_RELAY_URL);
                        if policy_url_eq_canonical(url, OFFICIAL_IROH_RELAY_URL) {
                            (
                                "relay.n0.iroh.link".to_owned(),
                                ("Iroh 官方节点", Tone::Neutral),
                                "HTTPS 加密信令通道".to_owned(),
                            )
                        } else {
                            (
                                policy_custom_node_name(&pol.custom_nodes, url),
                                ("自定义", Tone::Blue),
                                url.to_owned(),
                            )
                        }
                    }
                    SignalingTransportKind::Mqtt => {
                        let url = rule.url.as_deref().unwrap_or(OFFICIAL_MQTT_SIGNALING_URL);
                        if policy_url_eq_canonical(url, OFFICIAL_MQTT_SIGNALING_URL) {
                            (
                                "broker.emqx.io".to_owned(),
                                ("MQTT 信令", Tone::Neutral),
                                "MQTTS 加密信令通道".to_owned(),
                            )
                        } else {
                            (
                                policy_custom_node_name(&pol.custom_nodes, url),
                                ("自定义 MQTT", Tone::Blue),
                                url.to_owned(),
                            )
                        }
                    }
                    SignalingTransportKind::Irc => {
                        let url = rule.url.as_deref().unwrap_or(OFFICIAL_IRC_SIGNALING_URL);
                        if policy_url_eq_canonical(url, OFFICIAL_IRC_SIGNALING_URL) {
                            (
                                "irc.ergo.chat".to_owned(),
                                ("IRC 信令", Tone::Neutral),
                                "IRCS 加密信令通道".to_owned(),
                            )
                        } else {
                            (
                                policy_custom_node_name(&pol.custom_nodes, url),
                                ("自定义 IRC", Tone::Blue),
                                url.to_owned(),
                            )
                        }
                    }
                };
                let a11y = format!("启用信令通道 {title}");
                let mut trailing = view()
                    .flex_row()
                    .flex_shrink_0()
                    .items_center()
                    .gap(px(8.0));
                if editable {
                    trailing = trailing
                        .child(policy_reorder_buttons(
                            idx,
                            len,
                            move || draft.update(|pol| policy_move_item(&mut pol.signaling, idx, -1)),
                            move || draft.update(|pol| policy_move_item(&mut pol.signaling, idx, 1)),
                            p,
                        ))
                        .child(policy_switch(
                            a11y,
                            enabled,
                            false,
                            move |next| {
                                draft.update(|pol| {
                                    if let Some(entry) = pol.signaling.get_mut(idx) {
                                        entry.enabled = next;
                                    }
                                });
                            },
                            p,
                        ));
                } else {
                    trailing = trailing.child(
                        text(if enabled { "已启用" } else { "已停用" })
                            .text_size(px(12.0))
                            .text_color(p.text_3),
                    );
                }

                card = card.child(
                    apple_list_row(p, idx > 0)
                        .when(!enabled, |r| r.opacity(0.68))
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(
                                    view()
                                        .flex_row()
                                        .flex_wrap()
                                        .items_center()
                                        .gap(px(6.0))
                                        .child(
                                            text(title)
                                                .text_size(px(13.0))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(p.text_1),
                                        )
                                        .child(badge(tag.0, tag.1, p)),
                                )
                                .child(
                                    text(subtitle)
                                        .text_size(px(11.5))
                                        .text_color(p.text_2),
                                ),
                        )
                        .child(trailing),
                );
            }
            card.into_element()
        }))
        .child(when(
            move || all_signaling_disabled.get(),
            move || {
                view()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .p(px(10.0))
                    .rounded(px(10.0))
                    .bg(p.red_soft)
                    .border_1()
                    .border_color(p.red_border)
                    .child(
                        text("至少需保留一条启用的信令通道")
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.red_ink),
                    )
                    .child(when(
                        move || editable_by_local.get(),
                        move || {
                            action_button_xs(
                                "恢复默认信令",
                                ButtonVariant::Secondary,
                                p,
                                move || {
                                    draft.update(|pol| {
                                        for rule in &mut pol.signaling {
                                            if rule.kind == SignalingTransportKind::IrohRelay
                                                || rule.kind == SignalingTransportKind::Mqtt
                                            {
                                                rule.enabled = true;
                                            }
                                        }
                                        if !pol.signaling.iter().any(|r| r.enabled)
                                            && let Some(first) = pol.signaling.first_mut()
                                        {
                                            first.enabled = true;
                                        }
                                    });
                                },
                            )
                        },
                    ))
            },
        ));

    // 5. Ordered Priority Table 3: Address Observation (`地址观测`)
    let observation_section = view()
        .flex_col()
        .gap(px(6.0))
        .child(section_block_header("地址观测优先级", p))
        .child(dynamic(move || {
            let editable = editable_by_local.get();
            let pol = draft.get();
            let len = pol.observation.len();
            let mut card = apple_group_card(p);
            for (idx, rule) in pol.observation.iter().enumerate() {
                let enabled = rule.enabled;
                let (title, tag, subtitle) = match rule.kind {
                    ObservationTransportKind::HttpsObserve => {
                        if policy_url_eq_canonical(&rule.url, OFFICIAL_HTTPS_OBSERVER_URL) {
                            (
                                "observe.jasper1024.com".to_owned(),
                                ("HTTPS 观测", Tone::Blue),
                                "HTTPS 加密地址观测".to_owned(),
                            )
                        } else {
                            (
                                policy_custom_node_name(&pol.custom_nodes, &rule.url),
                                ("自定义 HTTPS", Tone::Blue),
                                rule.url.clone(),
                            )
                        }
                    }
                    ObservationTransportKind::IrohQad => {
                        if policy_url_eq_canonical(&rule.url, OFFICIAL_IROH_RELAY_URL) {
                            (
                                "relay.n0.iroh.link".to_owned(),
                                ("Iroh 官方节点", Tone::Neutral),
                                "QUIC 加密地址观测".to_owned(),
                            )
                        } else {
                            (
                                policy_custom_node_name(&pol.custom_nodes, &rule.url),
                                ("自定义 QUIC", Tone::Blue),
                                rule.url.clone(),
                            )
                        }
                    }
                    ObservationTransportKind::Stun => {
                        if policy_url_eq_canonical(&rule.url, OFFICIAL_CLOUDFLARE_STUN_URL) {
                            (
                                "stun.cloudflare.com".to_owned(),
                                ("Cloudflare STUN", Tone::Neutral),
                                "标准 STUN 公网地址观测".to_owned(),
                            )
                        } else {
                            (
                                policy_custom_node_name(&pol.custom_nodes, &rule.url),
                                ("自定义 STUN", Tone::Blue),
                                rule.url.clone(),
                            )
                        }
                    }
                };
                let a11y = format!("启用地址观测 {title}");
                let mut trailing = view()
                    .flex_row()
                    .flex_shrink_0()
                    .items_center()
                    .gap(px(8.0));
                if editable {
                    trailing = trailing
                        .child(policy_reorder_buttons(
                            idx,
                            len,
                            move || {
                                draft.update(|pol| policy_move_item(&mut pol.observation, idx, -1))
                            },
                            move || {
                                draft.update(|pol| policy_move_item(&mut pol.observation, idx, 1))
                            },
                            p,
                        ))
                        .child(policy_switch(
                            a11y,
                            enabled,
                            false,
                            move |next| {
                                draft.update(|pol| {
                                    if let Some(entry) = pol.observation.get_mut(idx) {
                                        entry.enabled = next;
                                    }
                                });
                            },
                            p,
                        ));
                } else {
                    trailing = trailing.child(
                        text(if enabled { "已启用" } else { "已停用" })
                            .text_size(px(12.0))
                            .text_color(p.text_3),
                    );
                }

                card = card.child(
                    apple_list_row(p, idx > 0)
                        .when(!enabled, |r| r.opacity(0.68))
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(
                                    view()
                                        .flex_row()
                                        .flex_wrap()
                                        .items_center()
                                        .gap(px(6.0))
                                        .child(
                                            text(title)
                                                .text_size(px(13.0))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(p.text_1),
                                        )
                                        .child(badge(tag.0, tag.1, p)),
                                )
                                .child(
                                    text(subtitle)
                                        .text_size(px(11.5))
                                        .text_color(p.text_2),
                                ),
                        )
                        .child(trailing),
                );
            }
            card.into_element()
        }))
        .child(when(
            move || all_observation_disabled.get(),
            move || {
                inline_note(
                    "已关闭所有地址观测，跨网直连率将下降（局域网直连不受影响）。",
                    Tone::Amber,
                    p,
                )
            },
        ));

    // 6. Local Network Options (always editable on local device)
    let local_prefs = computed(move || state.with(|s| s.effective_local_network_prefs()));
    let editing_port = signal(false);
    let port_draft = signal(state.with_untracked(|s| {
        s.effective_local_network_prefs()
            .listen_port
            .map(|n| n.to_string())
            .unwrap_or_default()
    }));
    let port_error = signal(None::<String>);

    let local_network_card = apple_group_card(p)
        .child(
            view()
                .flex_col()
                .child(
                    apple_list_row(p, false)
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(row_title("本机固定监听端口", p))
                                .child(
                                    tabular_text(move || match local_prefs.get().listen_port {
                                        Some(port) => format!("当前固定端口 {port}（UDP / TCP）"),
                                        None => "当前自动分配端口（有公网映射时可固定）".to_owned(),
                                    })
                                    .text_size(px(11.5))
                                    .text_color(p.text_2),
                                ),
                        )
                        .child(dynamic(move || {
                            let is_open = editing_port.get();
                            action_button_xs(
                                if is_open { "收起" } else { "修改" },
                                if is_open {
                                    ButtonVariant::Ghost
                                } else {
                                    ButtonVariant::Secondary
                                },
                                p,
                                move || {
                                    let next = !editing_port.get_untracked();
                                    if next {
                                        port_draft.set(
                                            local_prefs
                                                .get_untracked()
                                                .listen_port
                                                .map(|n| n.to_string())
                                                .unwrap_or_default(),
                                        );
                                        port_error.set(None);
                                    }
                                    editing_port.set(next);
                                },
                            )
                        })),
                )
                .child(when(
                    move || editing_port.get(),
                    move || {
                        view()
                            .flex_col()
                            .gap(px(8.0))
                            .p(px(12.0))
                            .bg(p.bg_well)
                            .border_t_1()
                            .border_t_color(p.border)
                            .child(
                                style_input(input(), p)
                                    .label("本机固定监听端口")
                                    .placeholder("1024–65535，留空恢复自动分配")
                                    .value(move || port_draft.get())
                                    .on_change(move |v: &str| {
                                        port_draft.set(v.to_owned());
                                        port_error.set(None);
                                    }),
                            )
                            .child(dynamic(move || {
                                port_error.get().map(|err| inline_note(err, Tone::Red, p))
                            }))
                            .child(
                                button_row()
                                    .child(action_button_xs(
                                        "保存端口",
                                        ButtonVariant::Primary,
                                        p,
                                        move || {
                                            let raw = port_draft.get_untracked();
                                            let trimmed = raw.trim();
                                            let parsed = if trimmed.is_empty() {
                                                Ok(None)
                                            } else {
                                                match trimmed.parse::<u16>() {
                                                    Ok(port) if port >= 1024 => Ok(Some(port)),
                                                    _ => Err(()),
                                                }
                                            };
                                            match parsed {
                                                Ok(listen_port) => {
                                                    let mut prefs: LocalNetworkPrefs =
                                                        state.with_untracked(|s| {
                                                            s.effective_local_network_prefs()
                                                        });
                                                    prefs.listen_port = listen_port;
                                                    port_error.set(None);
                                                    editing_port.set(false);
                                                    ui.send(Action::SaveLocalNetworkPrefs(prefs));
                                                }
                                                Err(()) => {
                                                    port_error.set(Some(
                                                        "请输入 1024–65535 之间的有效端口号，或留空恢复自动分配。"
                                                            .to_owned(),
                                                    ));
                                                }
                                            }
                                        },
                                    ))
                                    .child(action_button_xs(
                                        "取消",
                                        ButtonVariant::Ghost,
                                        p,
                                        move || {
                                            port_error.set(None);
                                            editing_port.set(false);
                                        },
                                    )),
                            )
                    },
                )),
        )
        .child(
            apple_list_row(p, true)
                .child(
                    view()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.0))
                        .gap(px(2.0))
                        .child(row_title("计量网络暂停成员中继", p))
                        .child(
                            text("处于移动热点或计量网络时，暂停为其他成员转发流量。")
                                .text_size(px(11.5))
                                .text_color(p.text_2),
                        ),
                )
                .child(dynamic(move || {
                    let paused_on_metered = local_prefs.get().pause_member_relay_on_metered;
                    policy_switch(
                        "计量网络暂停成员中继",
                        paused_on_metered,
                        false,
                        move |next| {
                            let mut prefs =
                                state.with_untracked(|s| s.effective_local_network_prefs());
                            prefs.pause_member_relay_on_metered = next;
                            ui.send(Action::SaveLocalNetworkPrefs(prefs));
                        },
                        p,
                    )
                })),
        )
        .child(
            apple_list_row(p, true)
                .child(
                    view()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.0))
                        .gap(px(2.0))
                        .child(row_title("优先直连物理网卡", p))
                        .child(
                            text("优先经物理网卡直连与探测，绕过系统全局 VPN。")
                                .text_size(px(11.5))
                                .text_color(p.text_2),
                        ),
                )
                .child(dynamic(move || {
                    let prefers_physical = local_prefs.get().egress_mode.prefers_physical_uplink();
                    policy_switch(
                        "优先直连物理网卡",
                        prefers_physical,
                        false,
                        move |next| {
                            let mut prefs =
                                state.with_untracked(|s| s.effective_local_network_prefs());
                            prefs.egress_mode = if next {
                                LocalEgressMode::PhysicalPreferred
                            } else {
                                LocalEgressMode::StrictSystemTunnel
                            };
                            ui.send(Action::SaveLocalNetworkPrefs(prefs));
                        },
                        p,
                    )
                })),
        );

    let netcheck_card = netcheck_relay_status_view(ui.state, p);
    let member_relay_card = member_relay_toggle_card(ui, p);

    view()
        .flex_col()
        .gap(px(14.0))
        .child(policy_header_card)
        .child(custom_servers_section)
        .child(data_relays_section)
        .child(signaling_section)
        .child(observation_section)
        .child(
            view()
                .flex_col()
                .gap(px(6.0))
                .child(section_block_header("本机网络选项与实时探测", p))
                .child(local_network_card)
                .child(member_relay_card)
                .child(
                    apple_group_card(p)
                        .child(view().p(px(14.0)).child(netcheck_card))
                        .child(
                            apple_list_row(p, true)
                                .child(
                                    text("实时探测就近中继延迟或进入连接体检。")
                                        .text_size(px(11.5))
                                        .text_color(p.text_3)
                                        .flex_1(),
                                )
                                .child(
                                    button_row()
                                        .child(action_button_xs(
                                            "刷新探测",
                                            ButtonVariant::Secondary,
                                            p,
                                            move || ui.send(Action::RunNetcheck),
                                        ))
                                        .child(action_button_xs(
                                            "连接体检 ›",
                                            ButtonVariant::Primary,
                                            p,
                                            move || ui.open_diag(None),
                                        )),
                                ),
                        ),
                ),
        )
        .into_element()
}

fn member_relay_toggle_card(ui: Ui, p: UiPalette) -> AnyElement {
    if !member_relay_supported() {
        return apple_group_card(p)
            .child(
                apple_list_row(p, false).child(
                    view()
                        .flex_col()
                        .flex_1()
                        .gap(px(2.0))
                        .child(row_title("允许本机临时协助转发", p))
                        .child(
                            text("当前宿主未开放成员数据中继控制。")
                                .text_size(px(12.0))
                                .text_color(p.text_2),
                        ),
                ),
            )
            .into_element();
    }

    let status = member_relay_status_memo(ui);
    apple_group_card(p)
        .child(
            apple_list_row(p, false)
                .child(
                    view()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.0))
                        .gap(px(2.0))
                        .child(row_title("允许本机临时协助转发", p))
                        .child(
                            text(move || match status.get() {
                                Some(Some(_)) => {
                                    "当其他成员设备直连受限时，允许借道本机转发加密数据。"
                                }
                                Some(None) => "本机资源策略已禁用成员协助转发。",
                                None => "等待链路模块就绪后读取协助转发状态。",
                            })
                            .text_size(px(12.0))
                            .text_color(p.text_2),
                        ),
                )
                .child(dynamic(move || match status.get() {
                    Some(Some(enabled)) => ios_switch(
                        Some(SharedString::from("允许本机临时协助转发")),
                        move || enabled,
                        false,
                        false,
                        move |next| set_member_relay_enabled(ui, next),
                        p,
                    ),
                    _ => ios_switch(
                        Some(SharedString::from("允许本机临时协助转发")),
                        || false,
                        true,
                        false,
                        |_| (),
                        p,
                    ),
                })),
        )
        .into_element()
}

// ---------------------------------------------------------------------------
// Subpage 4: Backup (Encrypted backup + Recovery export + Segmented verify +
//            Honest CLI note + In-place Leave network confirmation)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum VerifyCardMode {
    EncryptedFile,
    PaperCard,
}

fn backup_page(ui: Ui, p: UiPalette) -> AnyElement {
    let state = ui.state;
    let send = ui.dispatch();
    let backup_open = signal(false);
    let recovery_export_open = signal(false);
    let verify_open = signal(false);
    let leave_confirm_open = signal(false);

    let holds_genesis = computed(move || state.with(|s| s.holds_genesis));
    let backup_state = computed(move || state.with(|s| s.backup_export.clone()));
    let local_device = computed(move || state.with(|s| s.devices.iter().find(|d| d.own).cloned()));

    let send_backup = send.clone();
    let send_recovery = send.clone();
    let send_verify = send.clone();

    let card_backup = apple_group_card(p)
        .child(
            view()
                .flex_col()
                .child(
                    apple_list_row(p, false)
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(row_title("加密备份包", p))
                                .child(
                                    text("使用口令加密导出本机身份与网络状态，用于重装或迁移备份。")
                                        .text_size(px(12.0))
                                        .text_color(p.text_2),
                                )
                                .child(dynamic(move || backup_status_note(&backup_state.get(), p))),
                        )
                        .child(dynamic(move || {
                            let running = secret_job_running(state);
                            action_button_xs(
                                if backup_open.get() { "收起" } else { "导出备份" },
                                if backup_open.get() {
                                    ButtonVariant::Ghost
                                } else {
                                    ButtonVariant::Secondary
                                },
                                p,
                                move || backup_open.set(!backup_open.get_untracked()),
                            )
                            .disabled(running)
                        })),
                )
                .child(when(
                    move || backup_open.get(),
                    move || {
                        view()
                            .px(px(14.0))
                            .pb(px(14.0))
                            .child(encrypted_backup_form(
                                state,
                                send_backup.clone(),
                                move || backup_open.set(false),
                                p,
                            ))
                    },
                )),
        )
        .child(
            view()
                .flex_col()
                .child(
                    apple_list_row(p, true)
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(3.0))
                                .child(
                                    view()
                                        .flex_row()
                                        .flex_wrap()
                                        .items_center()
                                        .gap(px(6.0))
                                        .child(row_title("创世凭证与离线恢复卡", p))
                                        .child(dynamic(move || {
                                            if holds_genesis.get() {
                                                badge("本机持有创世凭证", Tone::Blue, p)
                                            } else {
                                                badge("非创世保管设备", Tone::Neutral, p)
                                            }
                                        })),
                                )
                                .child(
                                    text("创世离线恢复卡用于极端故障下找回整个私有网管理权。")
                                        .text_size(px(12.0))
                                        .text_color(p.text_2),
                                ),
                        )
                        .child(when(holds_genesis, move || {
                            dynamic(move || {
                                action_button_xs(
                                    if recovery_export_open.get() {
                                        "收起"
                                    } else {
                                        "导出恢复卡"
                                    },
                                    if recovery_export_open.get() {
                                        ButtonVariant::Ghost
                                    } else {
                                        ButtonVariant::Secondary
                                    },
                                    p,
                                    move || {
                                        recovery_export_open
                                            .set(!recovery_export_open.get_untracked())
                                    },
                                )
                            })
                        })),
                )
                .child(when(
                    move || holds_genesis.get() && recovery_export_open.get(),
                    move || {
                        let dispatch = send_recovery.clone();
                        view().px(px(14.0)).pb(px(14.0)).child(recovery_save_view(
                            state,
                            move |action| dispatch(action),
                            false,
                            p,
                        ))
                    },
                )),
        )
        .child(
            view()
                .flex_col()
                .child(
                    apple_list_row(p, true)
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(3.0))
                                .child(row_title("校验离线恢复卡", p))
                                .child(
                                    text("支持校验加密恢复文件或纸质恢复卡，仅离线核对不改变当前身份。")
                                        .text_size(px(12.0))
                                        .text_color(p.text_2),
                                )
                                .child(verification_result_view(state, p)),
                        )
                        .child(dynamic(move || {
                            let running = secret_job_running(state);
                            action_button_xs(
                                if verify_open.get() { "收起" } else { "开始校验" },
                                if verify_open.get() {
                                    ButtonVariant::Ghost
                                } else {
                                    ButtonVariant::Secondary
                                },
                                p,
                                move || verify_open.set(!verify_open.get_untracked()),
                            )
                            .disabled(running)
                        })),
                )
                .child(when(
                    move || verify_open.get(),
                    move || {
                        view()
                            .px(px(14.0))
                            .pb(px(14.0))
                            .child(segmented_verify_form(
                                state,
                                send_verify.clone(),
                                move || verify_open.set(false),
                                p,
                            ))
                    },
                )),
        );

    let card_cli_ops = apple_group_card(p).child(
        view()
            .flex_col()
            .gap(px(6.0))
            .p(px(14.0))
            .child(row_title("换新设备迁移、备份导入与密钥轮换", p))
            .child(
                text("当前桌面界面尚未开放备份导入、换机身份迁移与网络密钥轮换操作。如需执行这些管理操作，请在对应节点使用 miocube 命令行工具（CLI）。")
                    .text_size(px(12.0))
                    .text_color(p.text_2),
            )
            .child(dynamic(move || {
                local_device.get().map(|d| {
                    text(format!("本机节点 ID：{}", grouped_node_id(&d.id)))
                        .font_family("Consolas, monospace")
                        .text_size(px(11.0))
                        .text_color(p.text_3)
                })
            })),
    );

    let card_leave = when(
        move || local_device.with(Option::is_some),
        move || {
            let can_leave = computed(move || {
                local_device.with(|d| {
                    d.as_ref()
                        .is_some_and(|d| !d.administrator || holds_genesis.get())
                })
            });
            apple_group_card(p)
                .border_color(p.red_border)
                .child(dynamic(move || {
                    if !leave_confirm_open.get() {
                        view()
                            .flex_col()
                            .items_center()
                            .gap(px(6.0))
                            .p(px(12.0))
                            .child(
                                button()
                                    .accessibility_label(Some(SharedString::from("退出当前网络")))
                                    .w_full()
                                    .py(px(8.0))
                                    .rounded(px(10.0))
                                    .items_center()
                                    .justify_center()
                                    .bg(Color::TRANSPARENT)
                                    .hover(|s| s.bg(p.red_soft))
                                    .disabled(!can_leave.get())
                                    .on_press(move || leave_confirm_open.set(true))
                                    .child(
                                        text("退出当前网络…")
                                            .text_size(px(13.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(if can_leave.get() {
                                                p.red
                                            } else {
                                                p.text_3
                                            }),
                                    ),
                            )
                            .child(when(
                                move || !can_leave.get(),
                                move || {
                                    inline_note(
                                        "管理员退出需要创世确认。本机未持有创世凭证，无法直接退出。",
                                        Tone::Amber,
                                        p,
                                    )
                                },
                            ))
                            .into_element()
                    } else {
                        let local = local_device.get_untracked();
                        let requires_genesis = local.as_ref().is_some_and(|d| d.administrator);
                        view()
                            .flex_col()
                            .gap(px(10.0))
                            .p(px(14.0))
                            .bg(p.red_soft)
                            .child(inline_note(
                                if requires_genesis {
                                    "本机是管理员节点，退出将消耗一次创世确认并终止成员资格。若无其他保管设备，请务必先确认恢复卡可用。已保存的文件不受影响。"
                                } else {
                                    "退出后本机将终止当前网络的成员资格并断开连接，本地已保存的文件不会被删除。"
                                },
                                Tone::Red,
                                p,
                            ))
                            .child(
                                button_row()
                                    .justify_end()
                                    .child(action_button_sm(
                                        "取消",
                                        ButtonVariant::Secondary,
                                        p,
                                        move || leave_confirm_open.set(false),
                                    ))
                                    .child(action_button_sm(
                                        if requires_genesis {
                                            "签名并确认退出"
                                        } else {
                                            "确认退出网络"
                                        },
                                        ButtonVariant::Danger,
                                        p,
                                        move || {
                                            leave_confirm_open.set(false);
                                            dispatch_leave_local_network(ui, true);
                                        },
                                    )),
                            )
                            .into_element()
                    }
                }))
        },
    );

    view()
        .flex_col()
        .gap(px(12.0))
        .child(card_backup)
        .child(card_cli_ops)
        .child(card_leave)
        .into_element()
}

pub(crate) fn encrypted_backup_form(
    state: Signal<Snapshot>,
    send: Rc<dyn Fn(Action)>,
    close: impl Fn() + Copy + 'static,
    p: UiPalette,
) -> AnyElement {
    let passphrase = secret_signal();
    let confirm = secret_signal();
    let path = signal(String::new());
    let picker_error = signal(false);

    view()
        .flex_col()
        .gap(px(10.0))
        .p(px(12.0))
        .rounded(px(10.0))
        .bg(p.bg_well)
        .border_1()
        .border_color(p.border)
        .child(password_pair_box(passphrase, confirm, p))
        .child(
            view()
                .flex_col()
                .gap(px(6.0))
                .child(
                    text("保存路径")
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_2),
                )
                .child(
                    style_input(input(), p)
                        .label("保存路径")
                        .placeholder("选择保存位置或输入文件路径")
                        .value(move || path.get())
                        .on_change(move |v: &str| path.set(v.to_owned())),
                )
                .child(
                    action_button_xs("选择保存位置…", ButtonVariant::Secondary, p, move || {
                        spawn(async move {
                            match FileDialog::new()
                                .title("导出加密备份包")
                                .file_name("MioCube-加密备份.json")
                                .save_file()
                                .await
                            {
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
                    })
                    .self_start(),
                ),
        )
        .child(when(
            move || picker_error.get(),
            move || inline_note("无法打开保存窗口，请手动输入文件路径。", Tone::Red, p),
        ))
        .child(
            button_row()
                .child(dynamic(move || {
                    let enabled = !path.with(|s| s.trim().is_empty())
                        && secret_pair_matches(passphrase, confirm)
                        && !secret_job_running(state);
                    let send = send.clone();
                    action_button(
                        "导出加密备份",
                        ButtonVariant::Primary,
                        enabled,
                        move || {
                            let target = PathBuf::from(path.get_untracked().trim());
                            let secret = take_secret(passphrase);
                            confirm.set(LocalApiSecret::default());
                            send(Action::ExportEncryptedBackup {
                                path: target,
                                passphrase: secret,
                            });
                            close();
                        },
                        p,
                    )
                }))
                .child(action_button_sm("取消", ButtonVariant::Ghost, p, close)),
        )
        .into_element()
}

pub(crate) fn segmented_verify_form(
    state: Signal<Snapshot>,
    send: Rc<dyn Fn(Action)>,
    close: impl Fn() + Copy + 'static,
    p: UiPalette,
) -> AnyElement {
    let mode = signal(VerifyCardMode::EncryptedFile);
    let selected_file = signal(None::<PathBuf>);
    let pasted_card = secret_signal();
    let passphrase = secret_signal();
    let picker_error = signal(false);

    view()
        .flex_col()
        .gap(px(10.0))
        .p(px(12.0))
        .rounded(px(10.0))
        .bg(p.bg_well)
        .border_1()
        .border_color(p.border)
        .child(dynamic(move || {
            apple_seg_bar(p)
                .child(apple_seg_item(
                    "加密恢复文件",
                    mode.get() == VerifyCardMode::EncryptedFile,
                    move || mode.set(VerifyCardMode::EncryptedFile),
                    p,
                ))
                .child(apple_seg_item(
                    "纸质恢复卡",
                    mode.get() == VerifyCardMode::PaperCard,
                    move || {
                        passphrase.set(LocalApiSecret::default());
                        mode.set(VerifyCardMode::PaperCard);
                    },
                    p,
                ))
        }))
        .child(
            text(move || match mode.get() {
                VerifyCardMode::EncryptedFile => {
                    "选择或粘贴加密恢复卡内容，并输入导出时设置的口令。"
                }
                VerifyCardMode::PaperCard => "选择或粘贴纸质恢复卡完整文本，无需口令。",
            })
            .text_size(px(12.0))
            .text_color(p.text_2),
        )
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
                        .child(action_button_xs("清除文件", ButtonVariant::Ghost, p, move || {
                            selected_file.set(None);
                        }))
                },
            )
            .otherwise(move || secret_input_field("恢复卡文本内容", pasted_card, p)),
        )
        .child(
            action_button_xs("选择恢复卡文件…", ButtonVariant::Secondary, p, move || {
                spawn(async move {
                    match FileDialog::new()
                        .filter(FileFilter::new("恢复卡", ["txt", "json"]))
                        .open_file()
                        .await
                    {
                        Ok(Some(path)) => {
                            if selected_file.try_set(Some(path)) {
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
            })
            .self_start(),
        )
        .child(when(
            move || picker_error.get(),
            move || inline_note("无法打开文件选择窗口。", Tone::Red, p),
        ))
        .child(when(
            move || mode.get() == VerifyCardMode::EncryptedFile,
            move || secret_input_field("加密恢复卡口令", passphrase, p),
        ))
        .child(
            button_row()
                .child(dynamic(move || {
                    let has_source = selected_file.with(Option::is_some)
                        || pasted_card.with(|c| !c.trim().is_empty());
                    let pass_ok = match mode.get() {
                        VerifyCardMode::PaperCard => true,
                        VerifyCardMode::EncryptedFile => passphrase.with(|s| !s.is_empty()),
                    };
                    let enabled = has_source && pass_ok && !secret_job_running(state);
                    let send = send.clone();
                    action_button(
                        "开始校验",
                        ButtonVariant::Primary,
                        enabled,
                        move || {
                            let source = match selected_file.get_untracked() {
                                Some(path) => RecoveryCardSource::File(path),
                                None => RecoveryCardSource::Pasted(take_secret(pasted_card)),
                            };
                            let pass = match mode.get_untracked() {
                                VerifyCardMode::PaperCard => {
                                    passphrase.set(LocalApiSecret::default());
                                    None
                                }
                                VerifyCardMode::EncryptedFile => {
                                    let secret = take_secret(passphrase);
                                    (!secret.is_empty()).then_some(secret)
                                }
                            };
                            send(Action::VerifyRecoveryCard {
                                source,
                                passphrase: pass,
                            });
                            close();
                        },
                        p,
                    )
                }))
                .child(action_button_sm("取消", ButtonVariant::Ghost, p, close)),
        )
        .into_element()
}

// ---------------------------------------------------------------------------
// Subpage 5: Advanced (Intro text + 3 switches + Preferred terminal + Relay & ACL)
// ---------------------------------------------------------------------------

fn advanced_page(ui: Ui, p: UiPalette) -> AnyElement {
    let relay_summary_text = relay_summary_memo(ui);

    view()
        .flex_col()
        .gap(px(14.0))
        .child(
            text("这些选项面向远程开发与网络排障场景。开启后将在顶栏显示对应工作区透镜，或于窗口底部展示实时诊断状态条。")
                .text_size(px(12.5))
                .text_color(p.text_2),
        )
        .child(
            apple_group_card(p)
                .child(
                    apple_list_row(p, false)
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(row_title("远程开发", p))
                                .child(
                                    text("在顶栏启用「开发」透镜，管理远程终端、端口转发与本机开放端口。")
                                        .text_size(px(12.0))
                                        .text_color(p.text_2),
                                ),
                        )
                        .child(ios_switch(
                            Some(SharedString::from("远程开发")),
                            move || ui.dev_lens_enabled.get(),
                            false,
                            true,
                            move |next| ui.set_dev_lens_enabled(next),
                            p,
                        )),
                )
                .child(
                    apple_list_row(p, true)
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(row_title("虚拟私网", p))
                                .child(
                                    text("在顶栏启用「私网」透镜，管理私网设备、远端局域网与访问规则。")
                                        .text_size(px(12.0))
                                        .text_color(p.text_2),
                                ),
                        )
                        .child(ios_switch(
                            Some(SharedString::from("虚拟私网")),
                            move || ui.mesh_lens_enabled.get(),
                            false,
                            true,
                            move |next| ui.set_mesh_lens_enabled(next),
                            p,
                        )),
                )
                .child(
                    apple_list_row(p, true)
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(2.0))
                                .child(row_title("开发者实时诊断条", p))
                                .child(
                                    text("在窗口底部显示单行连接状态条（服务状态、直连设备数、RTT、虚拟私网）。")
                                        .text_size(px(12.0))
                                        .text_color(p.text_2),
                                ),
                        )
                        .child(ios_switch(
                            Some(SharedString::from("开发者实时诊断条")),
                            move || ui.developer_debug.get(),
                            false,
                            false,
                            move |next| ui.set_developer_debug(next),
                            p,
                        )),
                ),
        )
        .child(when(
            move || ui.dev_lens_enabled.get(),
            move || {
                apple_group_card(p).child(
                    view()
                        .flex_col()
                        .gap(px(8.0))
                        .px(px(14.0))
                        .py(px(12.0))
                        .child(row_title("首选终端应用", p))
                        .child(
                            text("点击设备或工作区时唤起的系统原生终端程序。")
                                .text_size(px(12.0))
                                .text_color(p.text_2),
                        )
                        .child(dynamic(move || {
                            let cur = ui.preferred_terminal.get();
                            TERMINAL_APP_OPTIONS.iter().fold(
                                view().flex_row().flex_wrap().gap(px(6.0)),
                                |row, (id, label)| {
                                    let active = cur == *id;
                                    let next_id = (*id).to_owned();
                                    row.child(action_button_xs(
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
            },
        ))
        .child(
            apple_group_card(p)
                .child(nav_row(
                    "网络中继",
                    Some("直连受限时自动回落中继与成员协助转发"),
                    move || relay_summary_text.get(),
                    false,
                    move || ui.overlay.set(Some(Overlay::Settings(SettingsSheetPage::Relay))),
                    p,
                ))
                .child(when(
                    move || ui.dev_lens_enabled.get() || ui.mesh_lens_enabled.get(),
                    move || {
                        nav_row(
                            "开发与私网本机服务权限",
                            Some("管理远程开发服务白名单与虚拟私网入站规则"),
                            || "查看".to_owned(),
                            true,
                            move || {
                                ui.overlay.set(Some(Overlay::Settings(
                                    SettingsSheetPage::LocalServices,
                                )));
                            },
                            p,
                        )
                    },
                )),
        )
        .into_element()
}

// ---------------------------------------------------------------------------
// Shared helpers (secrets, inputs, badges, formatting)
// ---------------------------------------------------------------------------

fn row_title(label: &'static str, p: UiPalette) -> Text {
    text(label)
        .text_size(px(13.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(p.text_1)
}

pub(crate) fn style_input(input: nsh_base::Input, p: UiPalette) -> nsh_base::Input {
    input
        .w_full()
        .h(px(34.0))
        .px(px(10.0))
        .rounded(px(8.0))
        .border_1()
        .border_color(p.border_strong)
        .bg(p.bg_elevated)
        .text_color(p.text_1)
        .focus(|s| s.border_color(p.accent))
}

fn secret_signal() -> Signal<LocalApiSecret> {
    signal_with(LocalApiSecret::default(), SignalEquals::Never)
}

fn take_secret(secret: Signal<LocalApiSecret>) -> LocalApiSecret {
    let mut value = LocalApiSecret::default();
    secret.update(|source| std::mem::swap(&mut value, source));
    value
}

fn secret_pair_matches(first: Signal<LocalApiSecret>, second: Signal<LocalApiSecret>) -> bool {
    first.with(|value| {
        value.encode_utf16().count() >= 8 && second.with(|again| value.as_str() == again.as_str())
    })
}

pub(crate) fn secret_job_running(state: Signal<Snapshot>) -> bool {
    state.with(|s| s.recovery_verification_running || s.backup_export == BackupExportState::Saving)
}

fn secret_input_field(label: &'static str, value: Signal<LocalApiSecret>, p: UiPalette) -> View {
    view()
        .flex_col()
        .gap(px(5.0))
        .child(
            text(label)
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.text_2),
        )
        .child(
            style_input(input(), p)
                .label(label)
                .masked(true)
                .value(move || value.with(|v| v.as_str().to_owned()))
                .on_change(move |text: &str| value.set(text.to_owned().into())),
        )
}

fn password_pair_box(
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
        .gap(px(8.0))
        .child(secret_input_field("设置加密口令（至少 8 位）", passphrase, p))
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
        .child(secret_input_field("再次确认口令", confirm, p))
        .child(when(
            move || mismatch.get(),
            move || inline_note("两次输入的口令不一致。", Tone::Amber, p),
        ))
}

pub(crate) fn backup_status_note(state: &BackupExportState, p: UiPalette) -> Option<View> {
    Some(match state {
        BackupExportState::Idle => return None,
        BackupExportState::Saving => inline_note("正在生成并写入加密备份包…", Tone::Blue, p),
        BackupExportState::Saved => inline_note("加密备份包已保存。", Tone::Green, p),
        BackupExportState::Failed(msg) => inline_note(
            format!("导出失败：{}", crate::sanitize_diagnostic_text(msg)),
            Tone::Red,
            p,
        ),
    })
}

pub(crate) fn verification_result_view(state: Signal<Snapshot>, p: UiPalette) -> AnyElement {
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
            Some(inline_note("正在离线校验恢复卡…", Tone::Blue, p))
        } else {
            result.as_ref().map(|r| verification_outcome_note(r, p))
        }
    })
}

fn verification_outcome_note(result: &VerifyRecoveryOutcome, p: UiPalette) -> View {
    if result.ok {
        let detail = result.network_id.map_or_else(
            || "恢复卡校验通过。".to_owned(),
            |id| format!("校验通过 · 网络 ID：{} / {}", id.root, id.genesis),
        );
        return inline_note(detail, Tone::Green, p);
    }
    let message = match result.message.as_str() {
        "invalid recovery card or passphrase" => "恢复卡或口令不正确，请核对后重试。",
        "could not read the selected recovery card" => "无法读取所选恢复卡，请重新选择文件。",
        "recovery card input is too large" => "恢复卡内容过长，请检查文件或粘贴内容。",
        "invalid recovery card text" => "恢复卡不是有效的文本文件。",
        "后台服务控制连接尚未就绪。" => "后台服务尚未连接，请稍后重试。",
        _ => "恢复卡校验失败，请检查文件与口令后重试。",
    };
    inline_note(message, Tone::Red, p)
}

pub(crate) fn netcheck_summary_badge(report: &NetcheckReport) -> &'static str {
    match report.summary_code {
        LocalApiNetcheckSummary::DirectReady => "直连就绪",
        LocalApiNetcheckSummary::SymmetricNatRelayFallback => "对称 NAT · 中继兜底",
        LocalApiNetcheckSummary::RelayOnly => "仅中继",
        LocalApiNetcheckSummary::UdpRestricted => "UDP 受限",
        LocalApiNetcheckSummary::Offline => "外网不可达",
    }
}

pub(crate) fn netcheck_summary_tone(report: &NetcheckReport) -> Tone {
    match report.summary_code {
        LocalApiNetcheckSummary::DirectReady => Tone::Green,
        LocalApiNetcheckSummary::SymmetricNatRelayFallback
        | LocalApiNetcheckSummary::RelayOnly
        | LocalApiNetcheckSummary::UdpRestricted => Tone::Amber,
        LocalApiNetcheckSummary::Offline => Tone::Red,
    }
}

fn preferred_relay_brief(report: &NetcheckReport) -> String {
    let mut best: Option<(usize, bool, &str, u64)> = None;
    for (idx, relay) in report.relays.iter().enumerate() {
        if let RelayProbeOutcome::Reachable { rtt_ms } = relay.probe {
            let better = match best {
                None => true,
                Some((_, prev_pref, _, prev_rtt)) => {
                    (relay.preferred && !prev_pref)
                        || (relay.preferred == prev_pref && rtt_ms < prev_rtt)
                }
            };
            if better {
                best = Some((idx, relay.preferred, relay.name.as_str(), rtt_ms));
            }
        }
    }
    if let Some((idx, _, name, rtt_ms)) = best {
        format!("{} · {rtt_ms}ms", sanitize_relay_name(name, idx))
    } else {
        "自动优选".to_owned()
    }
}

pub(crate) fn sanitize_relay_name(raw: &str, idx: usize) -> String {
    let clean = crate::sanitize_diagnostic_text(raw);
    if !clean.is_empty()
        && clean.parse::<std::net::IpAddr>().is_err()
        && clean
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.'))
    {
        clean
    } else {
        format!("中继 {}", idx + 1)
    }
}

fn relay_state_brief(state: &Snapshot) -> String {
    #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
    {
        let line = state.links.diagnostic(&state.devices).link_line;
        match line.rsplit_once(" · ").map(|(_, tail)| tail) {
            Some("中继开") => "自动优选 · 协助转发开".to_owned(),
            Some("中继关") => "自动优选".to_owned(),
            Some("中继禁用") => "成员中继禁用".to_owned(),
            _ => "自动优选".to_owned(),
        }
    }
    #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
    {
        let _ = state;
        "自动优选".to_owned()
    }
}

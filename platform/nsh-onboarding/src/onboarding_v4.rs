//! Day-0 welcome screen and optional initial network-access-policy builder (v4).
//!
//! Default screen remains visually restrained (Brand hero + local name capsule +
//! Create / Join entry cards + subtle collapsed "自定义接入策略（进阶）" toggle).
//! Expanding reveals the same 3 ordered NetworkAccessPolicy tables (`信令通道`,
//! `打洞观测`, `数据中继`) and a skin-native custom server probe modal gated on
//! real `Action::ProbeCustomNode` results.

use std::{collections::BTreeSet, rc::Rc};

use miocube_types::host_ipc::LocalApiSecret;
use nsh_base::{button, input};
use nsh_core::{
    Color,
    element::{AnyElement, dynamic, when},
    prelude::*,
};

use crate::{
    node::{
        Action, CustomNodeCapability, CustomNodeProbeUiState, CustomNodeSpec, DataRelayRule,
        NetworkAccessPolicy, NetworkPolicyValidationError, OFFICIAL_CLOUDFLARE_STUN_URL,
        OFFICIAL_HTTPS_OBSERVER_URL, OFFICIAL_IRC_SIGNALING_URL, OFFICIAL_IROH_RELAY_URL,
        OFFICIAL_MQTT_SIGNALING_URL, ObservationRule, ObservationTransportKind,
        RelayAuthProbeOutcome, SignalingRule, SignalingTransportKind, Snapshot,
        split_url_and_token,
    },
    onboarding_v3::style_input_for_skin,
    recovery_v3::Dispatch,
    shell_android_v4::m3_switch,
    shell_win11_v4::fluent_toggle_switch,
    theme_v4::{PlatformSkin, tabular_text},
    ui_icons::{FLUENT_ICON_STROKE, UiIcon, icon_view, icon_view_with_stroke},
    ui_kit::{
        ButtonVariant, Tone, UiPalette, action_button, action_button_sm, action_button_xs,
        apple_sheet, badge, fluent_content_dialog, inline_note, ios_switch, m3_bottom_sheet,
    },
};

fn infer_skin_from_palette(p: UiPalette) -> PlatformSkin {
    let elevated_rgb = (p.bg_elevated.0 >> 8) & 0x00ff_ffff;
    let footer_rgb = (p.bg_dialog_footer.0 >> 8) & 0x00ff_ffff;
    match (elevated_rgb, footer_rgb) {
        (0xfbfbfb, 0xf3f3f3) | (0x2b2b2b, 0x202020) => PlatformSkin::FluentWin11,
        (0xeceef4, _) | (0x282a2f, _) => PlatformSkin::Material3Android,
        (0xffffff, 0xf5f5f7) | (0x242426, 0x1c1c1e) => PlatformSkin::AppleDesktop,
        _ => PlatformSkin::current(),
    }
}

fn url_eq_canonical(a: &str, b: &str) -> bool {
    a.trim()
        .trim_end_matches('/')
        .eq_ignore_ascii_case(b.trim().trim_end_matches('/'))
}

fn short_host_from_url(url: &str) -> String {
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

fn custom_node_display_name(nodes: &[CustomNodeSpec], url: &str) -> String {
    nodes
        .iter()
        .find(|n| url_eq_canonical(&n.url, url))
        .and_then(|n| {
            n.label
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| short_host_from_url(url))
}

fn onboarding_policy_validation_msg(err: NetworkPolicyValidationError) -> &'static str {
    match err {
        NetworkPolicyValidationError::AllSignalingDisabled => "至少需保留一条启用的信令通道",
        NetworkPolicyValidationError::TooManyCustomNodes => "自定义服务器数量超出上限",
        NetworkPolicyValidationError::TooManyRules => "策略规则数量超出上限",
        NetworkPolicyValidationError::DuplicateOrEmptyNodeId => "自定义服务器标识不能为空或重复",
        NetworkPolicyValidationError::InvalidNodeUrl => {
            "自定义服务器地址格式无效（不可包含查询参数或 # 片段）"
        }
        NetworkPolicyValidationError::InvalidRuleUrl => "策略表规则地址无效",
        NetworkPolicyValidationError::EmptyAuthToken => "访问密钥不可为空白字符",
    }
}

fn relay_auth_outcome_view(outcome: Option<RelayAuthProbeOutcome>) -> (&'static str, Tone) {
    match outcome {
        Some(RelayAuthProbeOutcome::Authenticated) => ("鉴权通过", Tone::Green),
        Some(RelayAuthProbeOutcome::OpenNoTokenRequired) => ("开放节点（无需密钥）", Tone::Green),
        Some(RelayAuthProbeOutcome::AuthDenied) => ("密钥被拒绝（鉴权失败）", Tone::Red),
        Some(RelayAuthProbeOutcome::Unreachable) => ("节点不可达", Tone::Red),
        Some(RelayAuthProbeOutcome::NotIrohRelay) => ("非 Iroh 中继节点", Tone::Neutral),
        None => ("探测完成", Tone::Blue),
    }
}

fn probe_result_is_accepted<'a>(
    probe: &'a CustomNodeProbeUiState,
    current_clean_url: &str,
) -> Option<&'a miocube_types::network_policy::CustomNodeProbeResult> {
    let CustomNodeProbeUiState::Ready(res) = probe else {
        return None;
    };
    if res.detected_capabilities.is_empty() {
        return None;
    }
    if matches!(
        res.relay_auth,
        Some(RelayAuthProbeOutcome::AuthDenied | RelayAuthProbeOutcome::Unreachable)
    ) {
        return None;
    }
    if !url_eq_canonical(&res.canonical_url, current_clean_url) {
        return None;
    }
    Some(res)
}

fn readonly_cap_badges(caps: &BTreeSet<CustomNodeCapability>, p: UiPalette) -> View {
    let mut row = view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(6.0));
    for (cap, cap_lbl) in [
        (CustomNodeCapability::DataRelay, "数据中继"),
        (CustomNodeCapability::Signaling, "信令"),
        (CustomNodeCapability::Observation, "地址观测"),
    ] {
        let supported = caps.contains(&cap);
        row = row.child(badge(
            if supported {
                format!("✓ {cap_lbl}")
            } else {
                format!("— {cap_lbl}")
            },
            if supported {
                Tone::Green
            } else {
                Tone::Neutral
            },
            p,
        ));
    }
    row
}

fn move_rule_item<T>(items: &mut [T], idx: usize, delta: isize) {
    let target = idx as isize + delta;
    if target >= 0 && (target as usize) < items.len() {
        items.swap(idx, target as usize);
    }
}

fn add_day0_custom_node(
    policy: &mut NetworkAccessPolicy,
    clean_url: String,
    label: Option<String>,
    auth_token: Option<LocalApiSecret>,
    caps: BTreeSet<CustomNodeCapability>,
) {
    let mut seq = 1usize;
    let id = loop {
        let candidate = format!("day0-{seq}");
        if !policy.custom_nodes.iter().any(|n| n.id == candidate) {
            break candidate;
        }
        seq += 1;
    };
    policy.custom_nodes.push(CustomNodeSpec {
        id,
        url: clean_url.clone(),
        label,
        auth_token,
        capabilities: caps.clone(),
    });
    if caps.contains(&CustomNodeCapability::DataRelay)
        && !policy.data_relays.iter().any(|r| {
            matches!(
                r,
                DataRelayRule::ExternalRelay { url, .. } if url_eq_canonical(url, &clean_url)
            )
        })
    {
        policy.data_relays.insert(
            0,
            DataRelayRule::ExternalRelay {
                url: clean_url.clone(),
                enabled: true,
            },
        );
    }
    if caps.contains(&CustomNodeCapability::Signaling) {
        let low = clean_url.to_ascii_lowercase();
        let kind = if low.starts_with("mqtt://") || low.starts_with("mqtts://") {
            SignalingTransportKind::Mqtt
        } else if low.starts_with("irc://") || low.starts_with("ircs://") {
            SignalingTransportKind::Irc
        } else {
            SignalingTransportKind::IrohRelay
        };
        if !policy.signaling.iter().any(|r| {
            r.url
                .as_deref()
                .is_some_and(|u| url_eq_canonical(u, &clean_url))
        }) {
            policy.signaling.insert(
                0,
                SignalingRule {
                    kind,
                    url: Some(clean_url.clone()),
                    enabled: true,
                },
            );
        }
    }
    if caps.contains(&CustomNodeCapability::Observation) {
        let kind = if clean_url.to_ascii_lowercase().starts_with("stun://") {
            ObservationTransportKind::Stun
        } else {
            ObservationTransportKind::HttpsObserve
        };
        if !policy
            .observation
            .iter()
            .any(|r| url_eq_canonical(&r.url, &clean_url))
        {
            policy.observation.insert(
                0,
                ObservationRule {
                    kind,
                    url: clean_url,
                    enabled: true,
                },
            );
        }
    }
}

fn remove_day0_custom_node(policy: &mut NetworkAccessPolicy, node_id: &str) {
    let removed_url = policy
        .custom_nodes
        .iter()
        .find(|n| n.id == node_id)
        .map(|n| n.url.clone());
    policy.custom_nodes.retain(|n| n.id != node_id);
    if let Some(target_url) = removed_url
        && !policy
            .custom_nodes
            .iter()
            .any(|n| url_eq_canonical(&n.url, &target_url))
    {
        if !url_eq_canonical(&target_url, OFFICIAL_IROH_RELAY_URL) {
            policy.data_relays.retain(|r| {
                !matches!(
                    r,
                    DataRelayRule::ExternalRelay { url, .. } if url_eq_canonical(url, &target_url)
                )
            });
        }
        if !url_eq_canonical(&target_url, OFFICIAL_IROH_RELAY_URL)
            && !url_eq_canonical(&target_url, OFFICIAL_MQTT_SIGNALING_URL)
            && !url_eq_canonical(&target_url, OFFICIAL_IRC_SIGNALING_URL)
        {
            policy.signaling.retain(|r| {
                !r.url
                    .as_deref()
                    .is_some_and(|u| url_eq_canonical(u, &target_url))
            });
        }
        if !url_eq_canonical(&target_url, OFFICIAL_HTTPS_OBSERVER_URL)
            && !url_eq_canonical(&target_url, OFFICIAL_IROH_RELAY_URL)
            && !url_eq_canonical(&target_url, OFFICIAL_CLOUDFLARE_STUN_URL)
        {
            policy
                .observation
                .retain(|r| !url_eq_canonical(&r.url, &target_url));
        }
    }
}

fn day0_skin_icon(skin: PlatformSkin, icon: UiIcon, size_px: f32, stroke: Color) -> CanvasView {
    if skin == PlatformSkin::FluentWin11 {
        icon_view_with_stroke(icon, size_px, stroke, FLUENT_ICON_STROKE)
    } else {
        icon_view(icon, size_px, stroke)
    }
}

fn day0_reorder_controls(
    skin: PlatformSkin,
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
    let is_android = skin == PlatformSkin::Material3Android;
    let btn_size = if is_android { 48.0 } else { 24.0 };
    let radius = match skin {
        PlatformSkin::FluentWin11 => 4.0,
        PlatformSkin::Material3Android => 12.0,
        PlatformSkin::AppleDesktop => 6.0,
    };

    let arrow_btn = |glyph: &'static str,
                     a11y: &'static str,
                     disabled: bool,
                     on_press: Rc<dyn Fn()>| {
        button()
            .accessibility_label(Some(SharedString::from(a11y)))
            .disabled(disabled)
            .disabled_style(|s| s.opacity(0.35))
            .size(px(btn_size))
            .rounded(px(radius))
            .bg(p.bg_subtle)
            .border_1()
            .border_color(p.border)
            .items_center()
            .justify_center()
            .when(!disabled, |b| b.hover(move |s| s.bg(p.bg_hover)))
            .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
            .on_press(move || {
                if !disabled {
                    on_press();
                }
            })
            .child(
                text(glyph)
                    .text_size(px(12.0))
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
            .child(arrow_btn("↑", "上移优先级", up_disabled, Rc::new(on_up)))
            .child(arrow_btn("↓", "下移优先级", down_disabled, Rc::new(on_down))),
    )
}

fn day0_rule_switch(
    skin: PlatformSkin,
    a11y: String,
    enabled: bool,
    on_toggle: impl Fn(bool) + 'static,
    p: UiPalette,
) -> AnyElement {
    match skin {
        PlatformSkin::FluentWin11 => fluent_toggle_switch(
            Some(SharedString::from(a11y)),
            move || enabled,
            false,
            false,
            on_toggle,
            p,
        ),
        PlatformSkin::Material3Android => {
            m3_switch(Some(SharedString::from(a11y)), move || enabled, false, on_toggle, p)
        }
        PlatformSkin::AppleDesktop => ios_switch(
            Some(SharedString::from(a11y)),
            move || enabled,
            false,
            true,
            on_toggle,
            p,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn day0_priority_row(
    skin: PlatformSkin,
    icon: UiIcon,
    title: String,
    tag: Option<(&'static str, Tone)>,
    subtitle: String,
    idx: usize,
    len: usize,
    enabled: bool,
    on_up: impl Fn() + 'static,
    on_down: impl Fn() + 'static,
    on_toggle: impl Fn(bool) + 'static,
    p: UiPalette,
) -> View {
    let is_android = skin == PlatformSkin::Material3Android;
    let a11y = format!("切换 {title}");
    if is_android {
        let top_r = if idx == 0 { 24.0 } else { 6.0 };
        let bot_r = if idx + 1 >= len { 24.0 } else { 6.0 };
        let top_line = view()
            .flex_row()
            .w_full()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .child(
                view()
                    .flex_row()
                    .flex_1()
                    .min_w(px(0.0))
                    .items_center()
                    .gap(px(10.0))
                    .child(day0_skin_icon(skin, icon, 18.0, p.text_2))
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
                                            .text_size(px(13.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text_1),
                                    )
                                    .child(tag.map(|(lbl, tone)| badge(lbl, tone, p))),
                            )
                            .child(text(subtitle).text_size(px(11.5)).text_color(p.text_2)),
                    ),
            )
            .child(day0_rule_switch(skin, a11y, enabled, on_toggle, p));
        let mut card = view()
            .flex_col()
            .w_full()
            .gap(px(4.0))
            .px(px(14.0))
            .py(px(10.0))
            .rounded_t(px(top_r))
            .rounded_b(px(bot_r))
            .bg(p.bg_card)
            .border_1()
            .border_color(p.border)
            .when(!enabled, |v| v.opacity(0.68))
            .child(top_line);
        if len > 1 {
            card = card.child(
                view()
                    .flex_row()
                    .w_full()
                    .items_center()
                    .justify_end()
                    .gap(px(4.0))
                    .child(day0_reorder_controls(skin, idx, len, on_up, on_down, p)),
            );
        }
        return card;
    }

    let mut row = view()
        .flex_row()
        .w_full()
        .min_h(px(42.0))
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .px(px(10.0))
        .py(px(7.0))
        .bg(p.bg_card)
        .border_1()
        .border_color(p.border)
        .when(skin == PlatformSkin::FluentWin11, |v| {
            v.border_b_color(p.ctrl_border_bottom)
        })
        .when(!enabled, |v| v.opacity(0.68));
    row = match skin {
        PlatformSkin::FluentWin11 => row.rounded(px(4.0)),
        PlatformSkin::AppleDesktop => row.rounded(px(8.0)),
        PlatformSkin::Material3Android => unreachable!(),
    };
    row
        .child(
            view()
                .flex_row()
                .flex_1()
                .min_w(px(0.0))
                .items_center()
                .gap(px(8.0))
                .child((len > 1).then(|| day0_skin_icon(skin, UiIcon::Grip, 13.0, p.text_3)))
                .child(day0_skin_icon(skin, icon, 15.0, p.text_2))
                .child(
                    view()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.0))
                        .gap(px(1.0))
                        .child(
                            view()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap(px(6.0))
                                .child(
                                    text(title)
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.text_1),
                                )
                                .child(tag.map(|(lbl, tone)| badge(lbl, tone, p))),
                        )
                        .child(text(subtitle).text_size(px(11.0)).text_color(p.text_2)),
                ),
        )
        .child(
            view()
                .flex_row()
                .flex_shrink_0()
                .items_center()
                .gap(px(6.0))
                .child(day0_reorder_controls(skin, idx, len, on_up, on_down, p))
                .child(day0_rule_switch(skin, a11y, enabled, on_toggle, p)),
        )
}

pub(crate) fn welcome_screen(
    state: Signal<Snapshot>,
    alias: Signal<String>,
    join_open: Signal<bool>,
    send: Dispatch,
    p: UiPalette,
) -> AnyElement {
    let skin = infer_skin_from_palette(p);
    let is_android = skin == PlatformSkin::Material3Android;
    let is_win11 = skin == PlatformSkin::FluentWin11;

    let editing_name = signal(false);
    let shown_name = computed(move || {
        let draft = alias.get();
        let trimmed = draft.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
        state.with(|s| {
            s.display_name
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| "系统默认名称".to_owned())
        })
    });

    // Optional Day-0 custom network policy state (untouched => dispatches Action::Create)
    let policy_open = signal(false);
    let policy_draft = signal(NetworkAccessPolicy::default_official());
    let add_node_modal_open = signal(false);
    let node_url_input = signal(String::new());
    let node_token_input = signal_with(LocalApiSecret::default(), SignalEquals::Never);
    let node_label_input = signal(String::new());
    let modal_notice = signal(None::<(Tone, String)>);
    let policy_notice = signal(None::<(Tone, String)>);

    let policy_customized =
        computed(move || policy_draft.with(|pol| *pol != NetworkAccessPolicy::default_official()));
    let policy_validation = computed(move || policy_draft.with(NetworkAccessPolicy::validate));
    let all_signaling_disabled =
        computed(move || policy_draft.with(|pol| !pol.signaling.iter().any(|r| r.enabled)));
    let all_observation_disabled =
        computed(move || policy_draft.with(|pol| !pol.observation.iter().any(|r| r.enabled)));
    let pure_p2p_selected = computed(move || {
        policy_draft.with(|pol| !pol.data_relays.iter().any(DataRelayRule::is_enabled))
    });

    let send_join = send.clone();
    let send_create = send.clone();
    let send_modal_probe = send.clone();
    let send_modal_clear = send;

    let close_add_modal = {
        let send_clear = send_modal_clear.clone();
        Rc::new(move || {
            add_node_modal_open.set(false);
            node_url_input.set(String::new());
            node_token_input.set(LocalApiSecret::default());
            node_label_input.set(String::new());
            modal_notice.set(None);
            send_clear(Action::ClearCustomNodeProbe);
        })
    };

    let open_add_modal = {
        let send_clear = send_modal_clear;
        Rc::new(move || {
            node_url_input.set(String::new());
            node_token_input.set(LocalApiSecret::default());
            node_label_input.set(String::new());
            modal_notice.set(None);
            send_clear(Action::ClearCustomNodeProbe);
            add_node_modal_open.set(true);
        })
    };

    // Skin-native modal for adding & probing a custom node
    let custom_node_modal = when(
        move || add_node_modal_open.get(),
        move || {
            let send_probe = send_modal_probe.clone();
            let close_for_cancel = close_add_modal.clone();
            let close_for_done = close_add_modal.clone();
            let close_for_shell = close_add_modal.clone();

            let probe_panel = dynamic(move || {
                let probe = state.with(|s| s.custom_node_probe.clone());
                let raw_url = node_url_input.get();
                let clean_current = split_url_and_token(&raw_url)
                    .map(|(u, _)| u)
                    .unwrap_or_else(|_| raw_url.trim().to_owned());

                match probe {
                    CustomNodeProbeUiState::Idle => view()
                        .flex_col()
                        .gap(px(8.0))
                        .p(px(12.0))
                        .rounded(px(if is_win11 { 4.0 } else { 10.0 }))
                        .bg(p.bg_subtle)
                        .border_1()
                        .border_color(p.border)
                        .child(readonly_cap_badges(&BTreeSet::new(), p))
                        .child(
                            text("请先点击「探测节点能力」，探测通过后自动勾选能力并启用添加。")
                                .text_size(px(12.0))
                                .text_color(p.text_2),
                        )
                        .into_element(),
                    CustomNodeProbeUiState::Probing { url } => {
                        inline_note(format!("正在探测 {url} 的节点能力…"), Tone::Blue, p)
                            .into_element()
                    }
                    CustomNodeProbeUiState::Failed(err) => {
                        inline_note(crate::sanitize_diagnostic_text(&err), Tone::Red, p)
                            .into_element()
                    }
                    CustomNodeProbeUiState::Ready(res) => {
                        let (auth_lbl, auth_tone) = relay_auth_outcome_view(res.relay_auth);
                        let url_stale = !url_eq_canonical(&res.canonical_url, &clean_current);
                        let gate_hint = if url_stale {
                            Some(("地址已修改，请重新探测后再添加。", Tone::Amber))
                        } else if res.relay_auth == Some(RelayAuthProbeOutcome::AuthDenied) {
                            Some(("密钥鉴权未通过，请核对访问密钥后重新探测。", Tone::Red))
                        } else if res.relay_auth == Some(RelayAuthProbeOutcome::Unreachable)
                            || res.detected_capabilities.is_empty()
                        {
                            Some(("未识别到可用能力，请检查地址后重新探测。", Tone::Red))
                        } else {
                            None
                        };

                        view()
                            .flex_col()
                            .gap(px(8.0))
                            .p(px(12.0))
                            .rounded(px(if is_win11 { 4.0 } else { 10.0 }))
                            .bg(p.bg_subtle)
                            .border_1()
                            .border_color(p.border)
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
                                            .child(badge(auth_lbl, auth_tone, p))
                                            .child(res.rtt_ms.map(|rtt| {
                                                view()
                                                    .self_start()
                                                    .px(px(7.0))
                                                    .py(px(1.0))
                                                    .rounded_full()
                                                    .border_1()
                                                    .border_color(p.border)
                                                    .bg(p.bg_card)
                                                    .child(
                                                        tabular_text(format!("{rtt} ms"))
                                                            .text_size(px(11.0))
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .text_color(p.text_2),
                                                    )
                                            })),
                                    )
                                    .child(
                                        text(res.canonical_url.clone())
                                            .font_family("Consolas, monospace")
                                            .text_size(px(11.0))
                                            .text_color(p.text_3),
                                    ),
                            )
                            .child(res.observed_addr.as_deref().map(|addr| {
                                tabular_text(format!("观测外网地址：{addr}"))
                                    .font_family("Consolas, monospace")
                                    .text_size(px(11.5))
                                    .text_color(p.text_2)
                            }))
                            .child(readonly_cap_badges(&res.detected_capabilities, p))
                            .child(gate_hint.map(|(msg, tone)| inline_note(msg, tone, p)))
                            .into_element()
                    }
                }
            });

            let form_body = view()
                .flex_col()
                .gap(px(12.0))
                .child(
                    text("输入自建服务器地址并探测能力，通过后将自动加入对应策略表。")
                        .text_size(px(12.5))
                        .text_color(p.text_2),
                )
                .child(
                    view()
                        .flex_col()
                        .gap(px(4.0))
                        .child(text("服务器地址").text_size(px(12.5)).text_color(p.text_1))
                        .child(
                            style_input_for_skin(input(), skin, p)
                                .label("自定义节点地址")
                                .placeholder("https://relay.example.com（支持 mqtts://、ircs://、stun://）")
                                .value(move || node_url_input.get())
                                .on_change(move |value: &str| {
                                    if value.contains('?')
                                        && let Ok((clean_url, Some(extracted))) =
                                            split_url_and_token(value)
                                    {
                                        node_url_input.set(clean_url);
                                        node_token_input.set(extracted);
                                        modal_notice.set(Some((
                                            Tone::Blue,
                                            "已自动将 ?token= 拆分至访问密钥栏。".to_owned(),
                                        )));
                                    } else {
                                        node_url_input.set(value.to_owned());
                                        modal_notice.set(None);
                                    }
                                }),
                        ),
                )
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(8.0))
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(150.0))
                                .gap(px(4.0))
                                .child(text("访问密钥").text_size(px(12.5)).text_color(p.text_1))
                                .child(
                                    style_input_for_skin(input(), skin, p)
                                        .label("访问密钥")
                                        .masked(true)
                                        .placeholder("选填（不回显明文）")
                                        .value(move || {
                                            node_token_input.with(|v| v.as_str().to_owned())
                                        })
                                        .on_change(move |v: &str| {
                                            node_token_input.set(v.to_owned().into());
                                        }),
                                ),
                        )
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w(px(140.0))
                                .gap(px(4.0))
                                .child(text("显示名称").text_size(px(12.5)).text_color(p.text_1))
                                .child(
                                    style_input_for_skin(input(), skin, p)
                                        .label("节点名称")
                                        .placeholder("选填，默认使用域名")
                                        .value(move || node_label_input.get())
                                        .on_change(move |v: &str| {
                                            node_label_input.set(v.to_owned());
                                        }),
                                ),
                        ),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            text("节点能力（自动探测）")
                                .text_size(px(12.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_1),
                        )
                        .child(dynamic(move || {
                            let send_probe = send_probe.clone();
                            let probing = state.with(|s| {
                                matches!(s.custom_node_probe, CustomNodeProbeUiState::Probing { .. })
                            });
                            let has_url = !node_url_input.with(|u| u.trim().is_empty());
                            action_button(
                                if probing {
                                    "正在探测…"
                                } else {
                                    "探测节点能力"
                                },
                                ButtonVariant::Secondary,
                                !probing && has_url,
                                move || {
                                    let raw = node_url_input.get_untracked();
                                    match split_url_and_token(&raw) {
                                        Ok((clean_url, url_tok)) => {
                                            if let Some(tok) = url_tok {
                                                node_url_input.set(clean_url.clone());
                                                node_token_input.set(tok);
                                            }
                                            let auth_token = node_token_input.with_untracked(|t| {
                                                let trimmed = t.as_str().trim();
                                                (!trimmed.is_empty()).then(|| trimmed.to_owned())
                                            });
                                            modal_notice.set(None);
                                            send_probe(Action::ProbeCustomNode {
                                                url: clean_url,
                                                auth_token,
                                            });
                                        }
                                        Err(err) => {
                                            modal_notice.set(Some((Tone::Red, err)));
                                        }
                                    }
                                },
                                p,
                            )
                        })),
                )
                .child(probe_panel)
                .child(dynamic(move || {
                    modal_notice
                        .get()
                        .map(|(tone, msg)| inline_note(msg, tone, p))
                }));

            let footer = view()
                .flex_row()
                .w_full()
                .items_center()
                .justify_end()
                .gap(px(8.0))
                .child(action_button_sm(
                    "取消",
                    ButtonVariant::Secondary,
                    p,
                    move || close_for_cancel(),
                ))
                .child(dynamic(move || {
                    let close_done = close_for_done.clone();
                    let probe = state.with(|s| s.custom_node_probe.clone());
                    let raw_url = node_url_input.get();
                    let clean_current = split_url_and_token(&raw_url)
                        .map(|(u, _)| u)
                        .unwrap_or_else(|_| raw_url.trim().to_owned());
                    let accepted = probe_result_is_accepted(&probe, &clean_current).cloned();
                    let can_add = accepted.is_some();

                    action_button(
                        "添加",
                        ButtonVariant::Primary,
                        can_add,
                        move || {
                            let Some(res) = accepted.as_ref() else {
                                modal_notice.set(Some((
                                    Tone::Red,
                                    "请先探测节点能力并通过验证。".to_owned(),
                                )));
                                return;
                            };
                            let raw = node_url_input.get_untracked();
                            let (clean_url, url_tok) = match split_url_and_token(&raw) {
                                Ok(pair) => pair,
                                Err(err) => {
                                    modal_notice.set(Some((Tone::Red, err)));
                                    return;
                                }
                            };
                            let auth_token = url_tok.or_else(|| {
                                node_token_input.with_untracked(|t| {
                                    let trimmed = t.as_str().trim();
                                    (!trimmed.is_empty())
                                        .then(|| LocalApiSecret::from(trimmed.to_owned()))
                                })
                            });
                            let label = {
                                let trimmed = node_label_input.get_untracked().trim().to_owned();
                                (!trimmed.is_empty()).then_some(trimmed)
                            };
                            policy_draft.update(|pol| {
                                add_day0_custom_node(
                                    pol,
                                    clean_url,
                                    label,
                                    auth_token,
                                    res.detected_capabilities.clone(),
                                );
                            });
                            policy_notice.set(None);
                            close_done();
                        },
                        p,
                    )
                }));

            match skin {
                PlatformSkin::FluentWin11 => fluent_content_dialog(
                    &p,
                    "添加自定义服务器",
                    form_body.into_element(),
                    footer.into_element(),
                    move || close_for_shell(),
                ),
                PlatformSkin::Material3Android => m3_bottom_sheet(
                    &p,
                    Some("添加自定义服务器".to_owned()),
                    view()
                        .flex_col()
                        .gap(px(14.0))
                        .child(form_body)
                        .child(footer)
                        .into_element(),
                    move || close_for_shell(),
                ),
                PlatformSkin::AppleDesktop => apple_sheet(
                    "添加自定义服务器",
                    460.0,
                    None,
                    move || close_for_shell(),
                    p,
                )
                .child(form_body)
                .child(footer)
                .into_element(),
            }
        },
    );

    // Three ordered tables (Signaling, Observation, DataRelay)
    let build_signaling_table = move || -> View {
        view()
        .flex_col()
        .gap(px(6.0))
        .child(
            text("信令通道")
                .text_size(px(11.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text_2),
        )
        .child(dynamic(move || {
            let pol = policy_draft.get();
            let len = pol.signaling.len();
            let mut list = view().flex_col().gap(px(if is_android { 3.0 } else { 4.0 }));
            for (idx, rule) in pol.signaling.iter().enumerate() {
                let enabled = rule.enabled;
                let (icon, title, tag, subtitle) = match rule.kind {
                    SignalingTransportKind::MemberRelay => (
                        UiIcon::Devices,
                        "成员中继信令".to_owned(),
                        Some(("内置", Tone::Neutral)),
                        "经由同网在线正式成员交换打洞信令".to_owned(),
                    ),
                    SignalingTransportKind::IrohRelay => {
                        let url = rule.url.as_deref().unwrap_or(OFFICIAL_IROH_RELAY_URL);
                        if url_eq_canonical(url, OFFICIAL_IROH_RELAY_URL) {
                            (
                                UiIcon::Cloud,
                                "relay.n0.iroh.link".to_owned(),
                                Some(("Iroh 官方节点", Tone::Neutral)),
                                "HTTPS 加密信令 · n0 / Iroh".to_owned(),
                            )
                        } else {
                            (
                                UiIcon::Server,
                                custom_node_display_name(&pol.custom_nodes, url),
                                Some(("自定义", Tone::Blue)),
                                url.to_owned(),
                            )
                        }
                    }
                    SignalingTransportKind::Mqtt => {
                        let url = rule.url.as_deref().unwrap_or(OFFICIAL_MQTT_SIGNALING_URL);
                        if url_eq_canonical(url, OFFICIAL_MQTT_SIGNALING_URL) {
                            (
                                UiIcon::Network,
                                "broker.emqx.io".to_owned(),
                                Some(("EMQX 节点", Tone::Neutral)),
                                "MQTTS 加密信令备用通道 · 第三方服务".to_owned(),
                            )
                        } else {
                            (
                                UiIcon::Server,
                                custom_node_display_name(&pol.custom_nodes, url),
                                Some(("自定义 MQTT", Tone::Blue)),
                                url.to_owned(),
                            )
                        }
                    }
                    SignalingTransportKind::Irc => {
                        let url = rule.url.as_deref().unwrap_or(OFFICIAL_IRC_SIGNALING_URL);
                        if url_eq_canonical(url, OFFICIAL_IRC_SIGNALING_URL) {
                            (
                                UiIcon::Link,
                                "irc.ergo.chat".to_owned(),
                                Some(("Ergo 节点", Tone::Neutral)),
                                "IRCS 加密信令备用通道 · 第三方服务".to_owned(),
                            )
                        } else {
                            (
                                UiIcon::Server,
                                custom_node_display_name(&pol.custom_nodes, url),
                                Some(("自定义 IRC", Tone::Blue)),
                                url.to_owned(),
                            )
                        }
                    }
                };
                list = list.child(day0_priority_row(
                    skin,
                    icon,
                    title,
                    tag,
                    subtitle,
                    idx,
                    len,
                    enabled,
                    move || policy_draft.update(|pol| move_rule_item(&mut pol.signaling, idx, -1)),
                    move || policy_draft.update(|pol| move_rule_item(&mut pol.signaling, idx, 1)),
                    move |next| {
                        policy_draft.update(|pol| {
                            if let Some(entry) = pol.signaling.get_mut(idx) {
                                entry.enabled = next;
                            }
                        });
                    },
                    p,
                ));
            }
            list.into_element()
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
                    .px(px(12.0))
                    .py(px(8.0))
                    .rounded(px(if is_win11 { 4.0 } else { 8.0 }))
                    .bg(p.red_soft)
                    .border_1()
                    .border_color(p.red_border)
                    .child(
                        text("至少需保留一条启用的信令通道")
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.red_ink),
                    )
                    .child(action_button_xs(
                        "恢复默认信令",
                        ButtonVariant::Secondary,
                        p,
                        move || {
                            policy_draft.update(|pol| {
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
                    ))
            },
        ))
    };

    let build_observation_table = move || -> View {
        view()
        .flex_col()
        .gap(px(6.0))
        .child(
            text("打洞观测")
                .text_size(px(11.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text_2),
        )
        .child(dynamic(move || {
            let pol = policy_draft.get();
            let len = pol.observation.len();
            let mut list = view().flex_col().gap(px(if is_android { 3.0 } else { 4.0 }));
            for (idx, rule) in pol.observation.iter().enumerate() {
                let enabled = rule.enabled;
                let (icon, title, tag, subtitle) = match rule.kind {
                    ObservationTransportKind::HttpsObserve => {
                        if url_eq_canonical(&rule.url, OFFICIAL_HTTPS_OBSERVER_URL) {
                            (
                                UiIcon::Shield,
                                "observe.jasper1024.com".to_owned(),
                                Some(("默认首选", Tone::Blue)),
                                "HTTPS 加密地址观测 · 检测公网出口".to_owned(),
                            )
                        } else {
                            (
                                UiIcon::Server,
                                custom_node_display_name(&pol.custom_nodes, &rule.url),
                                Some(("自定义 HTTPS", Tone::Blue)),
                                rule.url.clone(),
                            )
                        }
                    }
                    ObservationTransportKind::IrohQad => {
                        if url_eq_canonical(&rule.url, OFFICIAL_IROH_RELAY_URL) {
                            (
                                UiIcon::Activity,
                                "relay.n0.iroh.link".to_owned(),
                                Some(("Iroh 官方节点", Tone::Neutral)),
                                "QUIC 地址观测 · n0 / Iroh".to_owned(),
                            )
                        } else {
                            (
                                UiIcon::Server,
                                custom_node_display_name(&pol.custom_nodes, &rule.url),
                                Some(("自定义 QUIC 观测", Tone::Blue)),
                                rule.url.clone(),
                            )
                        }
                    }
                    ObservationTransportKind::Stun => {
                        if url_eq_canonical(&rule.url, OFFICIAL_CLOUDFLARE_STUN_URL) {
                            (
                                UiIcon::Cloud,
                                "stun.cloudflare.com".to_owned(),
                                Some(("Cloudflare STUN", Tone::Neutral)),
                                "STUN 地址观测 · 第三方服务".to_owned(),
                            )
                        } else {
                            (
                                UiIcon::Server,
                                custom_node_display_name(&pol.custom_nodes, &rule.url),
                                Some(("自定义 STUN", Tone::Blue)),
                                rule.url.clone(),
                            )
                        }
                    }
                };
                list = list.child(day0_priority_row(
                    skin,
                    icon,
                    title,
                    tag,
                    subtitle,
                    idx,
                    len,
                    enabled,
                    move || {
                        policy_draft.update(|pol| move_rule_item(&mut pol.observation, idx, -1))
                    },
                    move || {
                        policy_draft.update(|pol| move_rule_item(&mut pol.observation, idx, 1))
                    },
                    move |next| {
                        policy_draft.update(|pol| {
                            if let Some(entry) = pol.observation.get_mut(idx) {
                                entry.enabled = next;
                            }
                        });
                    },
                    p,
                ));
            }
            list.into_element()
        }))
        .child(when(
            move || all_observation_disabled.get(),
            move || {
                inline_note(
                    "已关闭所有打洞观测，跨网直连率将下降（局域网直连不受影响）。",
                    Tone::Amber,
                    p,
                )
            },
        ))
    };

    let build_data_relay_table = move || -> View {
        view()
        .flex_col()
        .gap(px(6.0))
        .child(
            text("数据中继")
                .text_size(px(11.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text_2),
        )
        .child(dynamic(move || {
            let pol = policy_draft.get();
            let len = pol.data_relays.len();
            let mut list = view().flex_col().gap(px(if is_android { 3.0 } else { 4.0 }));
            for (idx, rule) in pol.data_relays.iter().enumerate() {
                let enabled = rule.is_enabled();
                let (icon, title, tag, subtitle) = match rule {
                    DataRelayRule::PreferredPeer { peer, .. } => {
                        let raw = peer.to_string();
                        (
                            UiIcon::Devices,
                            crate::short_id(&raw).to_owned(),
                            Some(("优先中继节点", Tone::Blue)),
                            "指定正式成员优先协助中继".to_owned(),
                        )
                    }
                    DataRelayRule::MemberOpportunistic { .. } => (
                        UiIcon::Network,
                        "成员协助中继".to_owned(),
                        Some(("内置", Tone::Neutral)),
                        "直连受限时由同网在线正式成员加密转发".to_owned(),
                    ),
                    DataRelayRule::ExternalRelay { url, .. } => {
                        if url_eq_canonical(url, OFFICIAL_IROH_RELAY_URL) {
                            (
                                UiIcon::Cloud,
                                "relay.n0.iroh.link".to_owned(),
                                Some(("Iroh 官方节点", Tone::Neutral)),
                                "HTTPS 加密中继 · n0 / Iroh".to_owned(),
                            )
                        } else {
                            (
                                UiIcon::Server,
                                custom_node_display_name(&pol.custom_nodes, url),
                                Some(("自定义", Tone::Blue)),
                                url.clone(),
                            )
                        }
                    }
                };
                list = list.child(day0_priority_row(
                    skin,
                    icon,
                    title,
                    tag,
                    subtitle,
                    idx,
                    len,
                    enabled,
                    move || {
                        policy_draft.update(|pol| move_rule_item(&mut pol.data_relays, idx, -1))
                    },
                    move || {
                        policy_draft.update(|pol| move_rule_item(&mut pol.data_relays, idx, 1))
                    },
                    move |next| {
                        policy_draft.update(|pol| {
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
            }
            list.into_element()
        }))
        .child(when(
            move || pure_p2p_selected.get(),
            move || {
                inline_note(
                    "已关闭所有数据中继（仅直连模式），严格 NAT 网络下可能无法连通。",
                    Tone::Amber,
                    p,
                )
            },
        ))
    };

    // Entry choice cards (Create on top, Join below; M3 Expressive grouped radii on Android)
    let entry_cards = view()
        .flex_col()
        .gap(px(if is_android { 2.0 } else { 10.0 }))
        .child(welcome_choice_card(
            skin,
            ChoiceCardPos::Top,
            UiIcon::Shield,
            "创建我的网络",
            "从这台设备起步，建立由你掌控的私有网络",
            true,
            move || {
                let name = alias.get_untracked().trim().to_owned();
                let draft = policy_draft.get_untracked();
                if draft == NetworkAccessPolicy::default_official() {
                    send_create(Action::Create(name));
                } else {
                    match draft.validate() {
                        Ok(()) => {
                            policy_notice.set(None);
                            send_create(Action::CreateTeamWithPolicy {
                                display_name: (!name.is_empty()).then_some(name),
                                policy: Some(draft),
                            });
                        }
                        Err(err) => {
                            policy_open.set(true);
                            policy_notice.set(Some((
                                Tone::Red,
                                onboarding_policy_validation_msg(err).to_owned(),
                            )));
                        }
                    }
                }
            },
            p,
        ))
        .child(welcome_choice_card(
            skin,
            ChoiceCardPos::Bottom,
            UiIcon::Qr,
            "加入已有网络",
            "出示配对二维码，或粘贴已有设备的邀请链接 / 入网码",
            false,
            move || {
                let name = alias.get_untracked().trim().to_owned();
                join_open.set(true);
                send_join(Action::Pair(name));
            },
            p,
        ));

    let hero_badge_radius = match skin {
        PlatformSkin::FluentWin11 => 8.0,
        PlatformSkin::Material3Android => 16.0,
        PlatformSkin::AppleDesktop => 14.0,
    };

    view()
        .flex_col()
        .gap(px(16.0))
        // Hero header
        .child(
            view()
                .flex_col()
                .items_center()
                .gap(px(8.0))
                .child(
                    view()
                        .size(px(48.0))
                        .rounded(px(hero_badge_radius))
                        .bg(p.accent_soft)
                        .border_1()
                        .border_color(p.accent_border)
                        .items_center()
                        .justify_center()
                        .child(day0_skin_icon(skin, UiIcon::Brand, 24.0, p.accent)),
                )
                .child(
                    text("你的设备，从此浑然一体")
                        .text_size(px(20.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_1),
                )
                .child(
                    text("将你的电脑与手机连成私密空间，点对点协同与共享。")
                        .text_size(px(12.5))
                        .text_color(p.text_2),
                ),
        )
        // Clickable local-name capsule (collapsed by default)
        .child(
            view()
                .flex_col()
                .items_center()
                .gap(px(8.0))
                .child(
                    button()
                        .accessibility_label(Some(SharedString::from("编辑本机名称")))
                        .min_h(px(if is_android { 48.0 } else { 28.0 }))
                        .px(px(12.0))
                        .py(px(5.0))
                        .rounded_full()
                        .bg(p.bg_subtle)
                        .border_1()
                        .border_color(p.border)
                        .hover(move |s| s.bg(p.bg_hover))
                        .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                        .items_center()
                        .justify_center()
                        .on_press(move || editing_name.set(!editing_name.get_untracked()))
                        .child(
                            text(move || format!("本机名称：{}", shown_name.get()))
                                .text_size(px(12.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_2),
                        ),
                )
                .child(when(
                    move || editing_name.get(),
                    move || {
                        view()
                            .w_full()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                style_input_for_skin(input(), skin, p)
                                    .flex_1()
                                    .label("本机名称")
                                    .placeholder("留空则使用系统设备名")
                                    .value(move || alias.get())
                                    .on_change(move |v: &str| alias.set(v.to_owned())),
                            )
                            .child(action_button_sm("完成", ButtonVariant::Secondary, p, move || {
                                editing_name.set(false);
                            }))
                    },
                )),
        )
        // Two primary entry cards
        .child(entry_cards)
        // Subtle collapsed bottom entry for initial NetworkAccessPolicy (advanced)
        .child(
            view()
                .flex_col()
                .w_full()
                .gap(px(8.0))
                .child(
                    button()
                        .accessibility_label(Some(SharedString::from("自定义接入策略（进阶）")))
                        .w_full()
                        .min_h(px(if is_android { 48.0 } else { 36.0 }))
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .px(px(12.0))
                        .py(px(8.0))
                        .rounded(px(match skin {
                            PlatformSkin::FluentWin11 => 4.0,
                            PlatformSkin::Material3Android => 16.0,
                            PlatformSkin::AppleDesktop => 10.0,
                        }))
                        .bg(p.bg_subtle)
                        .border_1()
                        .border_color(p.border)
                        .hover(move |s| s.bg(p.bg_hover))
                        .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                        .on_press(move || policy_open.set(!policy_open.get_untracked()))
                        .child(
                            view()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap(px(8.0))
                                .child(day0_skin_icon(skin, UiIcon::Server, 15.0, p.text_2))
                                .child(
                                    text("自定义接入策略（进阶）")
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.text_1),
                                )
                                .child(dynamic(move || {
                                    if policy_customized.get() {
                                        let node_cnt =
                                            policy_draft.with(|pol| pol.custom_nodes.len());
                                        let label = if pure_p2p_selected.get() {
                                            "仅直连".to_owned()
                                        } else if node_cnt > 0 {
                                            format!("已添加 {node_cnt} 台自建节点")
                                        } else {
                                            "已调整通道".to_owned()
                                        };
                                        Some(
                                            view()
                                                .self_start()
                                                .px(px(7.0))
                                                .py(px(1.0))
                                                .rounded_full()
                                                .border_1()
                                                .border_color(p.accent_border)
                                                .bg(p.accent_soft)
                                                .child(
                                                    tabular_text(label)
                                                        .text_size(px(11.0))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(p.accent),
                                                ),
                                        )
                                    } else {
                                        None
                                    }
                                })),
                        )
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap(px(4.0))
                                .child(
                                    text(move || if policy_open.get() { "收起" } else { "展开" })
                                        .text_size(px(12.0))
                                        .text_color(p.text_2),
                                )
                                .child((!is_android).then(|| {
                                    day0_skin_icon(skin, UiIcon::ChevronDown, 14.0, p.text_3)
                                })),
                        ),
                )
                .child(when(
                    move || policy_open.get(),
                    move || {
                        let open_modal = open_add_modal.clone();
                        view()
                            .flex_col()
                            .w_full()
                            .gap(px(12.0))
                            .p(px(12.0))
                            .rounded(px(match skin {
                                PlatformSkin::FluentWin11 => 4.0,
                                PlatformSkin::Material3Android => 18.0,
                                PlatformSkin::AppleDesktop => 12.0,
                            }))
                            .bg(p.bg_canvas)
                            .border_1()
                            .border_color(p.border)
                            .child(
                                view()
                                    .when(is_android, |v| v.flex_col().items_stretch())
                                    .when(!is_android, |v| {
                                        v.flex_row().flex_wrap().items_center().justify_between()
                                    })
                                    .w_full()
                                    .gap(px(8.0))
                                    .child(
                                        text("仅影响「创建我的网络」时的初始网络策略；未修改将采用默认配置。")
                                            .flex_1()
                                            .min_w(px(0.0))
                                            .text_size(px(11.5))
                                            .text_color(p.text_2),
                                    )
                                    .child(
                                        view()
                                            .flex_row()
                                            .flex_shrink_0()
                                            .items_center()
                                            .gap(px(6.0))
                                            .child(when(
                                                move || policy_customized.get(),
                                                move || {
                                                    action_button_xs(
                                                        "恢复默认策略",
                                                        ButtonVariant::Ghost,
                                                        p,
                                                        move || {
                                                            policy_draft.set(
                                                                NetworkAccessPolicy::default_official(),
                                                            );
                                                            policy_notice.set(None);
                                                        },
                                                    )
                                                },
                                            ))
                                            .child(action_button_xs(
                                                "添加服务器…",
                                                ButtonVariant::Secondary,
                                                p,
                                                move || open_modal(),
                                            )),
                                    ),
                            )
                            // Added custom nodes list
                            .child(dynamic(move || {
                                let nodes = policy_draft.with(|pol| pol.custom_nodes.clone());
                                (!nodes.is_empty()).then(|| {
                                    let mut list = view().flex_col().gap(px(6.0));
                                    for node in nodes {
                                        let display = node
                                            .label
                                            .as_deref()
                                            .map(str::trim)
                                            .filter(|v| !v.is_empty())
                                            .map(str::to_owned)
                                            .unwrap_or_else(|| short_host_from_url(&node.url));
                                        let has_token = node.auth_token.is_some();
                                        let remove_id = node.id.clone();
                                        let mut caps_row = view()
                                            .flex_row()
                                            .flex_wrap()
                                            .items_center()
                                            .gap(px(4.0));
                                        if has_token {
                                            caps_row =
                                                caps_row.child(badge("已配置密钥", Tone::Blue, p));
                                        }
                                        if node
                                            .capabilities
                                            .contains(&CustomNodeCapability::DataRelay)
                                        {
                                            caps_row =
                                                caps_row.child(badge("数据中继", Tone::Neutral, p));
                                        }
                                        if node
                                            .capabilities
                                            .contains(&CustomNodeCapability::Signaling)
                                        {
                                            caps_row =
                                                caps_row.child(badge("信令", Tone::Neutral, p));
                                        }
                                        if node
                                            .capabilities
                                            .contains(&CustomNodeCapability::Observation)
                                        {
                                            caps_row =
                                                caps_row.child(badge("地址观测", Tone::Neutral, p));
                                        }
                                        list = list.child(
                                            view()
                                                .flex_row()
                                                .items_center()
                                                .justify_between()
                                                .gap(px(8.0))
                                                .px(px(10.0))
                                                .py(px(7.0))
                                                .rounded(px(if is_win11 { 4.0 } else { 10.0 }))
                                                .bg(p.bg_card)
                                                .border_1()
                                                .border_color(p.border)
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
                                                                    text(display)
                                                                        .text_size(px(12.5))
                                                                        .font_weight(
                                                                            FontWeight::MEDIUM,
                                                                        )
                                                                        .text_color(p.text_1),
                                                                )
                                                                .child(caps_row),
                                                        )
                                                        .child(
                                                            text(node.url)
                                                                .font_family("Consolas, monospace")
                                                                .text_size(px(11.0))
                                                                .text_color(p.text_2),
                                                        ),
                                                )
                                                .child(action_button_xs(
                                                    "移除",
                                                    ButtonVariant::Ghost,
                                                    p,
                                                    move || {
                                                        let id = remove_id.clone();
                                                        policy_draft.update(|pol| {
                                                            remove_day0_custom_node(pol, &id);
                                                        });
                                                    },
                                                )),
                                        );
                                    }
                                    list
                                })
                            }))
                            // 3 full ordered tables
                            .child(build_signaling_table())
                            .child(build_observation_table())
                            .child(build_data_relay_table())
                            // Validation & notices
                            .child(dynamic(move || {
                                policy_validation.get().err().map(|err| {
                                    inline_note(onboarding_policy_validation_msg(err), Tone::Red, p)
                                })
                            }))
                            .child(dynamic(move || {
                                policy_notice
                                    .get()
                                    .map(|(tone, msg)| inline_note(msg, tone, p))
                            }))
                    },
                )),
        )
        .child(custom_node_modal)
        .into_element()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChoiceCardPos {
    Top,
    Bottom,
}

#[allow(clippy::too_many_arguments)]
fn welcome_choice_card(
    skin: PlatformSkin,
    pos: ChoiceCardPos,
    icon: UiIcon,
    title: &'static str,
    subtitle: &'static str,
    primary: bool,
    on_press: impl Fn() + 'static,
    p: UiPalette,
) -> AnyElement {
    let is_android = skin == PlatformSkin::Material3Android;
    let is_win11 = skin == PlatformSkin::FluentWin11;

    let mut card = button()
        .accessibility_label(Some(SharedString::from(title)))
        .w_full()
        .min_h(px(if is_android { 64.0 } else { 58.0 }))
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .p(px(14.0))
        .border_1()
        .border_color(if primary { p.accent_border } else { p.border })
        .when(is_win11 && !primary, |b| {
            b.border_b_color(p.ctrl_border_bottom)
        })
        .bg(if primary { p.accent_soft } else { p.bg_canvas })
        .hover(move |s| s.bg(p.bg_hover))
        .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
        .on_press(on_press);

    card = match skin {
        PlatformSkin::FluentWin11 => card.rounded(px(4.0)),
        PlatformSkin::Material3Android => match pos {
            ChoiceCardPos::Top => card.rounded_t(px(24.0)).rounded_b(px(6.0)),
            ChoiceCardPos::Bottom => card.rounded_t(px(6.0)).rounded_b(px(24.0)),
        },
        PlatformSkin::AppleDesktop => card.rounded(px(14.0)),
    };

    let icon_radius = match skin {
        PlatformSkin::FluentWin11 => 4.0,
        PlatformSkin::Material3Android => 12.0,
        PlatformSkin::AppleDesktop => 10.0,
    };

    card.child(
        view()
            .flex_row()
            .flex_1()
            .min_w(px(0.0))
            .items_center()
            .gap(px(12.0))
            .child(
                view()
                    .size(px(36.0))
                    .flex_shrink_0()
                    .rounded(px(icon_radius))
                    .bg(p.bg_card)
                    .border_1()
                    .border_color(p.border)
                    .items_center()
                    .justify_center()
                    .child(day0_skin_icon(
                        skin,
                        icon,
                        18.0,
                        if primary { p.accent } else { p.text_2 },
                    )),
            )
            .child(
                view()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.0))
                    .gap(px(2.0))
                    .child(
                        text(title)
                            .text_size(px(14.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text_1),
                    )
                    .child(
                        text(subtitle)
                            .text_size(px(12.0))
                            .text_color(p.text_2),
                    ),
            ),
    )
    .child((!is_android).then(|| day0_skin_icon(skin, UiIcon::ChevronRight, 15.0, p.text_3)))
    .into_element()
}

//! Day-0 welcome screen and optional initial network-access-policy builder (v4).

use std::{collections::BTreeSet, rc::Rc};

use miocube_types::host_ipc::LocalApiSecret;
use nsh_base::{button, input};
use nsh_core::{
    element::{dynamic, when},
    prelude::*,
};

use crate::{
    node::{
        Action, CustomNodeCapability, CustomNodeSpec, DataRelayRule, NetworkAccessPolicy,
        NetworkPolicyValidationError, OFFICIAL_HTTPS_OBSERVER_URL, OFFICIAL_IRC_SIGNALING_URL,
        OFFICIAL_IROH_RELAY_URL, OFFICIAL_MQTT_SIGNALING_URL, ObservationRule,
        ObservationTransportKind, SignalingRule, SignalingTransportKind, Snapshot,
        split_url_and_token,
    },
    onboarding_v3::style_input,
    recovery_v3::{Dispatch, gallery_icon},
    ui_icons::{UiIcon, icon_view},
    ui_kit::{
        ButtonVariant, Tone, UiPalette, action_button_sm, action_button_xs, badge, inline_note,
    },
};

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

fn infer_day0_caps(url: &str) -> (bool, bool, bool) {
    let low = url.trim().to_ascii_lowercase();
    if low.starts_with("stun://") {
        (false, false, true)
    } else if low.starts_with("mqtt://")
        || low.starts_with("mqtts://")
        || low.starts_with("irc://")
        || low.starts_with("ircs://")
    {
        (false, true, false)
    } else if low.contains("obs") && !low.contains("relay") {
        (false, false, true)
    } else {
        (true, true, false)
    }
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
        {
            policy
                .observation
                .retain(|r| !url_eq_canonical(&r.url, &target_url));
        }
    }
}

fn day0_toggle_chip(
    label: &'static str,
    active: impl Fn() -> bool + 'static,
    on_press: impl Fn() + 'static,
    p: UiPalette,
) -> AnyElement {
    let active = Rc::new(active);
    let a_bg = active.clone();
    let a_bd = active.clone();
    let a_fg = active.clone();
    let a_txt = active;
    button()
        .accessibility_label(Some(SharedString::from(label)))
        .h(px(28.0))
        .px(px(10.0))
        .rounded(px(6.0))
        .border_1()
        .bg(move || if a_bg() { p.accent_soft } else { p.bg_card })
        .border_color(move || if a_bd() { p.accent_border } else { p.border })
        .hover(move |s| s.bg(p.bg_hover))
        .items_center()
        .justify_center()
        .on_press(on_press)
        .child(
            text(move || {
                if a_txt() {
                    format!("✓ {label}")
                } else {
                    label.to_owned()
                }
            })
            .text_size(px(12.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(move || if a_fg() { p.accent_ink } else { p.text_2 }),
        )
        .into_element()
}

fn day0_channel_row(
    title: &'static str,
    subtitle: &'static str,
    enabled: impl Fn() -> bool + 'static,
    on_toggle: impl Fn(bool) + 'static,
    p: UiPalette,
) -> AnyElement {
    let enabled = Rc::new(enabled);
    let e_bg = enabled.clone();
    let e_bd = enabled.clone();
    let e_fg = enabled.clone();
    let e_txt = enabled.clone();
    let e_press = enabled;

    view()
        .flex_row()
        .w_full()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .px(px(10.0))
        .py(px(8.0))
        .rounded(px(8.0))
        .bg(p.bg_card)
        .border_1()
        .border_color(p.border)
        .child(
            view()
                .flex_col()
                .flex_1()
                .min_w(px(0.0))
                .gap(px(1.0))
                .child(
                    text(title)
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_1),
                )
                .child(text(subtitle).text_size(px(11.0)).text_color(p.text_2)),
        )
        .child(
            button()
                .accessibility_label(Some(SharedString::from(title)))
                .h(px(26.0))
                .px(px(10.0))
                .rounded(px(6.0))
                .border_1()
                .bg(move || if e_bg() { p.accent_soft } else { p.bg_subtle })
                .border_color(move || if e_bd() { p.accent_border } else { p.border })
                .hover(move |s| s.bg(p.bg_hover))
                .items_center()
                .justify_center()
                .on_press(move || on_toggle(!e_press()))
                .child(
                    text(move || if e_txt() { "已启用" } else { "已关闭" })
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(move || if e_fg() { p.accent_ink } else { p.text_2 }),
                ),
        )
        .into_element()
}

pub(crate) fn welcome_screen(
    state: Signal<Snapshot>,
    alias: Signal<String>,
    join_open: Signal<bool>,
    send: Dispatch,
    p: UiPalette,
) -> AnyElement {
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
    let node_url_input = signal(String::new());
    let node_token_input = signal_with(LocalApiSecret::default(), SignalEquals::Never);
    let node_label_input = signal(String::new());
    let cap_relay = signal(true);
    let cap_signal = signal(true);
    let cap_obs = signal(false);
    let policy_notice = signal(None::<(Tone, String)>);

    let policy_customized =
        computed(move || policy_draft.with(|pol| *pol != NetworkAccessPolicy::default_official()));
    let policy_validation = computed(move || policy_draft.with(NetworkAccessPolicy::validate));
    let pure_p2p_selected = computed(move || {
        policy_draft.with(|pol| !pol.data_relays.iter().any(DataRelayRule::is_enabled))
    });
    let member_relay_on = computed(move || {
        policy_draft.with(|pol| {
            pol.data_relays.iter().any(|r| {
                matches!(r, DataRelayRule::MemberOpportunistic { enabled: true })
            })
        })
    });
    let last_day0_probe = signal(None::<miocube_types::network_policy::CustomNodeProbeResult>);
    effect(move || {
        let probe = state.with(|s| s.custom_node_probe.clone());
        if policy_open.get_untracked()
            && let crate::node::CustomNodeProbeUiState::Ready(res) = probe
            && last_day0_probe.get_untracked().as_ref() != Some(&res)
        {
            last_day0_probe.set(Some(res.clone()));
            if !res.detected_capabilities.is_empty() {
                cap_relay.set(
                    res.detected_capabilities
                        .contains(&CustomNodeCapability::DataRelay),
                );
                cap_signal.set(
                    res.detected_capabilities
                        .contains(&CustomNodeCapability::Signaling),
                );
                cap_obs.set(
                    res.detected_capabilities
                        .contains(&CustomNodeCapability::Observation),
                );
                policy_notice.set(Some((
                    Tone::Green,
                    format!(
                        "探测通过{}，已自动回填节点能力。",
                        res.rtt_ms
                            .map_or_else(String::new, |ms| format!("（{ms} ms）"))
                    ),
                )));
            }
        }
    });

    let official_relay_on = computed(move || {
        policy_draft.with(|pol| {
            pol.data_relays.iter().any(|r| {
                matches!(
                    r,
                    DataRelayRule::ExternalRelay { url, enabled: true }
                        if url_eq_canonical(url, OFFICIAL_IROH_RELAY_URL)
                )
            }) || pol.signaling.iter().any(|r| {
                r.enabled
                    && r.kind == SignalingTransportKind::IrohRelay
                    && r.url
                        .as_deref()
                        .is_some_and(|u| url_eq_canonical(u, OFFICIAL_IROH_RELAY_URL))
            })
        })
    });
    let official_mqtt_on = computed(move || {
        policy_draft.with(|pol| {
            pol.signaling.iter().any(|r| {
                r.enabled
                    && r.kind == SignalingTransportKind::Mqtt
                    && r.url
                        .as_deref()
                        .is_some_and(|u| url_eq_canonical(u, OFFICIAL_MQTT_SIGNALING_URL))
            })
        })
    });
    let official_irc_on = computed(move || {
        policy_draft.with(|pol| {
            pol.signaling.iter().any(|r| {
                r.enabled
                    && r.kind == SignalingTransportKind::Irc
                    && r.url
                        .as_deref()
                        .is_some_and(|u| url_eq_canonical(u, OFFICIAL_IRC_SIGNALING_URL))
            })
        })
    });
    let official_https_obs_on = computed(move || {
        policy_draft.with(|pol| {
            pol.observation.iter().any(|r| {
                r.enabled
                    && r.kind == ObservationTransportKind::HttpsObserve
                    && url_eq_canonical(&r.url, OFFICIAL_HTTPS_OBSERVER_URL)
            })
        })
    });

    let send_join = send.clone();
    let send_probe_outer = send.clone();
    let send_create = send;

    view()
        .flex_col()
        .gap(px(16.0))
        // Hero header
        .child(
            view()
                .flex_col()
                .items_center()
                .gap(px(8.0))
                .child(gallery_icon(UiIcon::Network, p))
                .child(
                    text("你的设备，从此浑然一体")
                        .text_size(px(20.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_1),
                )
                .child(
                    text("将你的电脑与手机连成私密空间，点对点传输文件、跨屏控制与共享桌面。")
                        .text_size(px(12.5))
                        .text_color(p.text_2),
                ),
        )
        // Clickable local-name capsule (collapsed by default, expands inline on press)
        .child(
            view()
                .flex_col()
                .items_center()
                .gap(px(8.0))
                .child(
                    button()
                        .accessibility_label(Some(SharedString::from("编辑本机名称")))
                        .px(px(12.0))
                        .py(px(5.0))
                        .rounded_full()
                        .bg(p.bg_subtle)
                        .border_1()
                        .border_color(p.border)
                        .hover(move |s| s.bg(p.bg_hover))
                        .on_press(move || editing_name.set(!editing_name.get_untracked()))
                        .child(
                            text(move || format!("本机名称：{} ✎", shown_name.get()))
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
                                style_input(input(), p)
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
        // Two independent entry cards
        .child(
            view()
                .flex_col()
                .gap(px(10.0))
                .child(welcome_choice_card(
                    UiIcon::Qr,
                    "加入已有网络",
                    "出示配对二维码，或粘贴已有设备的邀请链接 / 入网码",
                    true,
                    move || {
                        let name = alias.get_untracked().trim().to_owned();
                        join_open.set(true);
                        send_join(Action::Pair(name));
                    },
                    p,
                ))
                .child(welcome_choice_card(
                    UiIcon::Shield,
                    "创建我的网络",
                    "从这台设备起步，建立由你掌控的私有网络",
                    false,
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
                )),
        )
        // Expandable Day-0 custom network access policy section (optional, collapsed by default)
        .child(
            view()
                .flex_col()
                .w_full()
                .gap(px(8.0))
                .child(
                    button()
                        .accessibility_label(Some(SharedString::from("自定义接入策略（可选）")))
                        .w_full()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .px(px(12.0))
                        .py(px(8.0))
                        .rounded(px(10.0))
                        .bg(p.bg_subtle)
                        .border_1()
                        .border_color(p.border)
                        .hover(move |s| s.bg(p.bg_hover))
                        .on_press(move || policy_open.set(!policy_open.get_untracked()))
                        .child(
                            view()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap(px(8.0))
                                .child(icon_view(UiIcon::Server, 15.0, p.text_2))
                                .child(
                                    text("自定义接入策略（可选）")
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.text_1),
                                )
                                .child(dynamic(move || {
                                    if policy_customized.get() {
                                        let node_cnt =
                                            policy_draft.with(|pol| pol.custom_nodes.len());
                                        let label = if pure_p2p_selected.get() {
                                            "已设仅直连".to_owned()
                                        } else if node_cnt > 0 {
                                            format!("已添加 {node_cnt} 个自建节点")
                                        } else {
                                            "已自定义通道".to_owned()
                                        };
                                        Some(badge(label, Tone::Blue, p))
                                    } else {
                                        None
                                    }
                                })),
                        )
                        .child(
                            text(move || if policy_open.get() { "收起 ▴" } else { "展开 ▾" })
                                .text_size(px(12.0))
                                .text_color(p.text_2),
                        ),
                )
                .child(when(
                    move || policy_open.get(),
                    move || {
                        view()
                            .flex_col()
                            .w_full()
                            .gap(px(10.0))
                            .p(px(12.0))
                            .rounded(px(12.0))
                            .bg(p.bg_canvas)
                            .border_1()
                            .border_color(p.border)
                            .child(
                                text("仅影响「创建我的网络」时的初始团队策略；未修改时将自动采用官方默认配置。")
                                    .text_size(px(11.5))
                                    .text_color(p.text_2),
                            )
                            // Custom node quick-add inputs
                            .child(
                                view()
                                    .flex_col()
                                    .gap(px(8.0))
                                    .child(
                                        style_input(input(), p)
                                            .label("自定义节点地址")
                                            .placeholder(
                                                "https://、mqtts://、ircs:// 或 stun://（支持 ?token=...）",
                                            )
                                            .value(move || node_url_input.get())
                                            .on_change(move |value: &str| {
                                                if value.contains('?')
                                                    && let Ok((clean_url, Some(extracted))) =
                                                        split_url_and_token(value)
                                                {
                                                    node_url_input.set(clean_url.clone());
                                                    node_token_input.set(extracted);
                                                    let (r, s, o) = infer_day0_caps(&clean_url);
                                                    cap_relay.set(r);
                                                    cap_signal.set(s);
                                                    cap_obs.set(o);
                                                    policy_notice.set(Some((
                                                        Tone::Blue,
                                                        "已自动将 ?token= 拆分至访问密钥栏。"
                                                            .to_owned(),
                                                    )));
                                                } else {
                                                    node_url_input.set(value.to_owned());
                                                    policy_notice.set(None);
                                                }
                                            }),
                                    )
                                    .child(
                                        view()
                                            .flex_row()
                                            .flex_wrap()
                                            .gap(px(8.0))
                                            .child(
                                                view().flex_1().min_w(px(150.0)).child(
                                                    style_input(input(), p)
                                                        .label("访问密钥")
                                                        .masked(true)
                                                        .placeholder("访问密钥（选填）")
                                                        .value(move || {
                                                            node_token_input
                                                                .with(|v| v.as_str().to_owned())
                                                        })
                                                        .on_change(move |v: &str| {
                                                            node_token_input
                                                                .set(v.to_owned().into());
                                                        }),
                                                ),
                                            )
                                            .child(
                                                view().flex_1().min_w(px(140.0)).child(
                                                    style_input(input(), p)
                                                        .label("节点名称")
                                                        .placeholder("显示名称（选填）")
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
                                            .flex_wrap()
                                            .items_center()
                                            .justify_between()
                                            .gap(px(6.0))
                                            .child(
                                                view()
                                                    .flex_row()
                                                    .flex_wrap()
                                                    .items_center()
                                                    .gap(px(6.0))
                                                    .child(day0_toggle_chip(
                                                        "数据中继",
                                                        move || cap_relay.get(),
                                                        move || {
                                                            cap_relay
                                                                .set(!cap_relay.get_untracked())
                                                        },
                                                        p,
                                                    ))
                                                    .child(day0_toggle_chip(
                                                        "信令",
                                                        move || cap_signal.get(),
                                                        move || {
                                                            cap_signal
                                                                .set(!cap_signal.get_untracked())
                                                        },
                                                        p,
                                                    ))
                                                    .child(day0_toggle_chip(
                                                        "地址观测",
                                                        move || cap_obs.get(),
                                                        move || {
                                                            cap_obs.set(!cap_obs.get_untracked())
                                                        },
                                                        p,
                                                    )),
                                            )
                                            .child(
                                                view()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap(px(6.0))
                                                    .child({
                                                        let send_probe = send_probe_outer.clone();
                                                        action_button_xs(
                                                            "探测能力",
                                                            ButtonVariant::Secondary,
                                                            p,
                                                            move || {
                                                                let raw =
                                                                    node_url_input.get_untracked();
                                                                match split_url_and_token(&raw) {
                                                                    Ok((clean_url, url_tok)) => {
                                                                        if let Some(tok) = url_tok {
                                                                            node_url_input.set(
                                                                                clean_url.clone(),
                                                                            );
                                                                            node_token_input
                                                                                .set(tok);
                                                                        }
                                                                        let auth_token =
                                                                            node_token_input
                                                                                .with_untracked(
                                                                                    |t| {
                                                                                        let trimmed =
                                                                                            t.as_str()
                                                                                                .trim();
                                                                                        (!trimmed
                                                                                            .is_empty())
                                                                                        .then(|| {
                                                                                            trimmed
                                                                                                .to_owned()
                                                                                        })
                                                                                    },
                                                                                );
                                                                        last_day0_probe.set(None);
                                                                        policy_notice.set(Some((
                                                                            Tone::Blue,
                                                                            "正在探测节点能力…"
                                                                                .to_owned(),
                                                                        )));
                                                                        send_probe(
                                                                            Action::ProbeCustomNode {
                                                                                url: clean_url,
                                                                                auth_token,
                                                                            },
                                                                        );
                                                                    }
                                                                    Err(err) => {
                                                                        policy_notice.set(Some((
                                                                            Tone::Red,
                                                                            err,
                                                                        )));
                                                                    }
                                                                }
                                                            },
                                                        )
                                                    })
                                                    .child(action_button_xs(
                                                        "添加节点",
                                                        ButtonVariant::Secondary,
                                                        p,
                                                        move || {
                                                    let raw = node_url_input.get_untracked();
                                                    let (clean_url, url_tok) =
                                                        match split_url_and_token(&raw) {
                                                            Ok(pair) => pair,
                                                            Err(err) => {
                                                                policy_notice
                                                                    .set(Some((Tone::Red, err)));
                                                                return;
                                                            }
                                                        };
                                                    let mut caps = BTreeSet::new();
                                                    if cap_relay.get_untracked() {
                                                        caps.insert(
                                                            CustomNodeCapability::DataRelay,
                                                        );
                                                    }
                                                    if cap_signal.get_untracked() {
                                                        caps.insert(
                                                            CustomNodeCapability::Signaling,
                                                        );
                                                    }
                                                    if cap_obs.get_untracked() {
                                                        caps.insert(
                                                            CustomNodeCapability::Observation,
                                                        );
                                                    }
                                                    if caps.is_empty() {
                                                        policy_notice.set(Some((
                                                            Tone::Red,
                                                            "请至少勾选一项节点能力。".to_owned(),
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
                                                    policy_draft.update(|pol| {
                                                        add_day0_custom_node(
                                                            pol, clean_url, label, auth_token, caps,
                                                        );
                                                    });
                                                    node_url_input.set(String::new());
                                                    node_token_input.set(LocalApiSecret::default());
                                                    node_label_input.set(String::new());
                                                    policy_notice.set(None);
                                                },
                                            )),
                                            ),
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
                                        list = list.child(
                                            view()
                                                .flex_row()
                                                .items_center()
                                                .justify_between()
                                                .gap(px(8.0))
                                                .px(px(10.0))
                                                .py(px(7.0))
                                                .rounded(px(8.0))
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
                                                                .child(has_token.then(|| {
                                                                    badge(
                                                                        "已配置密钥",
                                                                        Tone::Blue,
                                                                        p,
                                                                    )
                                                                })),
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
                            // Official channel quick toggles
                            .child(
                                view()
                                    .flex_col()
                                    .gap(px(6.0))
                                    .child(
                                        text("官方默认通道")
                                            .text_size(px(11.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.text_2),
                                    )
                                    .child(day0_channel_row(
                                        "成员设备接力中继",
                                        "直连受限时优先由团队内其他在线设备加密转发",
                                        move || member_relay_on.get(),
                                        move |next| {
                                            policy_draft.update(|pol| {
                                                for rule in &mut pol.data_relays {
                                                    if let DataRelayRule::MemberOpportunistic {
                                                        enabled,
                                                    } = rule
                                                    {
                                                        *enabled = next;
                                                    }
                                                }
                                            });
                                        },
                                        p,
                                    ))
                                    .child(day0_channel_row(
                                        "官方中继与信令",
                                        "relay.n0.iroh.link · HTTPS 中继与打洞信令",
                                        move || official_relay_on.get(),
                                        move |next| {
                                            policy_draft.update(|pol| {
                                                for rule in &mut pol.data_relays {
                                                    if let DataRelayRule::ExternalRelay {
                                                        url,
                                                        enabled,
                                                    } = rule
                                                        && url_eq_canonical(
                                                            url,
                                                            OFFICIAL_IROH_RELAY_URL,
                                                        )
                                                    {
                                                        *enabled = next;
                                                    }
                                                }
                                                for rule in &mut pol.signaling {
                                                    if rule.kind
                                                        == SignalingTransportKind::IrohRelay
                                                        && rule.url.as_deref().is_some_and(|u| {
                                                            url_eq_canonical(
                                                                u,
                                                                OFFICIAL_IROH_RELAY_URL,
                                                            )
                                                        })
                                                    {
                                                        rule.enabled = next;
                                                    }
                                                }
                                            });
                                        },
                                        p,
                                    ))
                                    .child(day0_channel_row(
                                        "官方 MQTT 加密信令备份",
                                        "broker.emqx.io · 加密打洞信令备份",
                                        move || official_mqtt_on.get(),
                                        move |next| {
                                            policy_draft.update(|pol| {
                                                for rule in &mut pol.signaling {
                                                    if rule.kind == SignalingTransportKind::Mqtt
                                                        && rule.url.as_deref().is_some_and(|u| {
                                                            url_eq_canonical(
                                                                u,
                                                                OFFICIAL_MQTT_SIGNALING_URL,
                                                            )
                                                        })
                                                    {
                                                        rule.enabled = next;
                                                    }
                                                }
                                            });
                                        },
                                        p,
                                    ))
                                    .child(day0_channel_row(
                                        "官方 IRC 加密信令备份",
                                        "irc.ergo.chat · 加密打洞信令备份",
                                        move || official_irc_on.get(),
                                        move |next| {
                                            policy_draft.update(|pol| {
                                                for rule in &mut pol.signaling {
                                                    if rule.kind == SignalingTransportKind::Irc
                                                        && rule.url.as_deref().is_some_and(|u| {
                                                            url_eq_canonical(
                                                                u,
                                                                OFFICIAL_IRC_SIGNALING_URL,
                                                            )
                                                        })
                                                    {
                                                        rule.enabled = next;
                                                    }
                                                }
                                            });
                                        },
                                        p,
                                    ))
                                    .child(day0_channel_row(
                                        "官方 HTTPS 加密观测",
                                        "observe.jasper1024.com · 公网出口地址观测",
                                        move || official_https_obs_on.get(),
                                        move |next| {
                                            policy_draft.update(|pol| {
                                                for rule in &mut pol.observation {
                                                    if rule.kind
                                                        == ObservationTransportKind::HttpsObserve
                                                        && url_eq_canonical(
                                                            &rule.url,
                                                            OFFICIAL_HTTPS_OBSERVER_URL,
                                                        )
                                                    {
                                                        rule.enabled = next;
                                                    }
                                                }
                                            });
                                        },
                                        p,
                                    )),
                            )
                            // Validation & pure-P2P notes
                            .child(dynamic(move || {
                                policy_validation.get().err().map(|err| {
                                    inline_note(onboarding_policy_validation_msg(err), Tone::Red, p)
                                })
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
                            .child(dynamic(move || {
                                policy_notice
                                    .get()
                                    .map(|(tone, msg)| inline_note(msg, tone, p))
                            }))
                            .child(when(
                                move || policy_customized.get(),
                                move || {
                                    view().flex_row().justify_end().child(action_button_xs(
                                        "恢复官方默认",
                                        ButtonVariant::Ghost,
                                        p,
                                        move || {
                                            policy_draft
                                                .set(NetworkAccessPolicy::default_official());
                                            policy_notice.set(None);
                                        },
                                    ))
                                },
                            ))
                    },
                )),
        )
        .into_element()
}

fn welcome_choice_card(
    icon: UiIcon,
    title: &'static str,
    subtitle: &'static str,
    primary: bool,
    on_press: impl Fn() + 'static,
    p: UiPalette,
) -> AnyElement {
    button()
        .accessibility_label(Some(SharedString::from(title)))
        .w_full()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .p(px(14.0))
        .rounded(px(14.0))
        .border_1()
        .border_color(if primary { p.accent_border } else { p.border })
        .bg(if primary { p.accent_soft } else { p.bg_canvas })
        .hover(|s| s.bg(p.bg_hover))
        .on_press(on_press)
        .child(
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
                        .rounded(px(10.0))
                        .bg(p.bg_card)
                        .border_1()
                        .border_color(p.border)
                        .items_center()
                        .justify_center()
                        .child(icon_view(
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
        .child(text("›").text_size(px(18.0)).text_color(p.text_3))
        .into_element()
}

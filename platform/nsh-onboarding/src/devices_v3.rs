//! Devices home. The host owns view state, navigation and native picker/viewer entry points.

use std::rc::Rc;

use miocube_types::NodeId;
use nsh_base::input;
use nsh_core::prelude::*;

use crate::{
    node::{AclService, Action, Device, PendingRequest, RuntimeMode, Snapshot, Stage},
    ui_icons::*,
    ui_kit::*,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DeviceDetailTab {
    #[default]
    Overview,
    LocalServices,
    Files,
    Forwarding,
    ConnectionAcl,
    Diagnostics,
}

/// Callbacks receive the original full device ID from `Snapshot::devices`.
#[derive(Clone)]
pub struct DeviceActions {
    /// Use the shell's normal host action dispatcher and its receipt/error surface.
    pub dispatch: Rc<dyn Fn(Action)>,
    /// Omit a callback when this host does not provide that native entry point.
    pub view_desktop: Option<Rc<dyn Fn(String)>>,
    pub send_files: Option<Rc<dyn Fn(String)>>,
}

#[derive(Clone)]
pub struct DevicesCallbacks {
    pub actions: DeviceActions,
    pub open_detail: Rc<dyn Fn(String, DeviceDetailTab)>,
    pub show_inbound_offer: Rc<dyn Fn(&InboundFileOffer)>,
    pub add_or_share: Option<Rc<dyn Fn()>>,
}

/// Keep these signals in the shell owner so detail navigation preserves search and scroll.
#[derive(Clone, Copy)]
pub struct DevicesHomeState {
    /// Logical window width, not physical pixels.
    pub width: Signal<f32>,
    pub search: Signal<String>,
    pub scroll_offset: Signal<Point<Points>>,
}

/// The files lane projects one live inbound task awaiting the user's decision.
/// `task_id` is the actual file-task ID, not a file name or selection ID.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InboundFileOffer {
    pub task_id: String,
    pub peer_id: String,
    pub name: String,
    pub size_bytes: u64,
    pub save_destination: Option<String>,
}

pub fn devices_view(
    state: Signal<Snapshot>,
    home: DevicesHomeState,
    inbound: Memo<Option<InboundFileOffer>>,
    callbacks: DevicesCallbacks,
    p: UiPalette,
) -> AnyElement {
    let devices = computed(move || {
        state.with(|snapshot| {
            let mut rows: Vec<_> = snapshot
                .devices
                .iter()
                .map(|device| device_card_state(snapshot, device))
                .collect();
            rows.sort_by_key(|row| !row.device.own);
            rows
        })
    });
    let matching = computed(move || {
        let query = home.search.with(|query| query.trim().to_lowercase());
        devices.with(|rows| {
            rows.iter()
                .filter(|row| matches_device(&row.device, &query))
                .cloned()
                .collect::<Vec<_>>()
        })
    });
    let online = computed(move || {
        matching.with(|rows| {
            rows.iter()
                .filter(|row| row.current)
                .cloned()
                .collect::<Vec<_>>()
        })
    });
    let other = computed(move || {
        matching.with(|rows| {
            rows.iter()
                .filter(|row| !row.current)
                .cloned()
                .collect::<Vec<_>>()
        })
    });
    let columns = computed(move || columns_for_width(home.width.get()));
    let padding = move || px(if home.width.get() < 780.0 { 15.0 } else { 28.0 });
    let has_query = computed(move || home.search.with(|query| !query.is_empty()));
    let requests = computed(move || {
        state.with(|snapshot| {
            snapshot
                .requests
                .first()
                .filter(|_| snapshot.administrator)
                .cloned()
                .into_iter()
                .collect::<Vec<_>>()
        })
    });
    let has_request = computed(move || requests.with(|rows| !rows.is_empty()));
    let dispatch = callbacks.actions.dispatch.clone();
    let offer_callbacks = callbacks.clone();
    let online_callbacks = callbacks.clone();
    let add = callbacks.add_or_share.clone();

    view()
        .flex_col()
        .flex_1()
        .min_h(px(0.0))
        .bg(p.bg_canvas)
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .flex_shrink_0()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .px(padding)
                .py(px(14.0))
                .border_b_1()
                .border_b_color(p.border)
                .bg(p.bg_card)
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(10.0))
                        .child(
                            text("我的设备")
                                .text_size(px(18.0))
                                .font_weight(FontWeight::SEMIBOLD),
                        )
                        .child(
                            text(move || {
                                let count = devices
                                    .with(|rows| rows.iter().filter(|row| row.online).count());
                                format!("{count} 台在线")
                            })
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
                        .child(search_field(home.search, has_query, p))
                        .child(add.map(|add| {
                            action_button(
                                "添加 / 分享",
                                ButtonVariant::Primary,
                                true,
                                move || add(),
                                p,
                            )
                        })),
                ),
        )
        .child(
            scroll()
                .flex_1()
                .min_h(px(0.0))
                .content_offset(home.scroll_offset.get_untracked())
                .on_scroll(move |event: &ScrollEvent| home.scroll_offset.set(event.offset))
                .child(
                    view()
                        .flex_col()
                        .gap(px(20.0))
                        .px(padding)
                        .py(px(16.0))
                        // Keep the priority strip outside both filtered list branches.
                        .child(
                            when(has_request, move || {
                                let dispatch = dispatch.clone();
                                each(
                                    requests,
                                    |request| (request.applicant.clone(), request.id.clone()),
                                    move |request, _| {
                                        approval_strip(state, request, dispatch.clone(), p)
                                    },
                                )
                            })
                            .otherwise(move || {
                                let callbacks = offer_callbacks.clone();
                                #[cfg(any(windows, test, not(feature = "host-runtime")))]
                                {
                                    let offers = computed(move || {
                                        inbound.get().into_iter().collect::<Vec<_>>()
                                    });
                                    each(
                                        offers,
                                        |offer| offer.task_id.clone(),
                                        move |offer, _| {
                                            inbound_strip(state, offer, callbacks.clone(), p)
                                        },
                                    )
                                }
                                #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
                                {
                                    let _ = (inbound, callbacks);
                                    Vec::<AnyElement>::new()
                                }
                            }),
                        )
                        .child(when(
                            move || matching.with(|rows| rows.is_empty()),
                            move || {
                                view().flex_col().items_center().child(
                                    when(has_query, move || {
                                        view()
                                            .flex_col()
                                            .items_center()
                                            .child(empty_state(
                                                "未找到匹配…",
                                                "试试设备名称或节点 ID。",
                                                p,
                                            ))
                                            .child(action_button(
                                                "清空搜索",
                                                ButtonVariant::Secondary,
                                                true,
                                                move || home.search.set(String::new()),
                                                p,
                                            ))
                                    })
                                    .otherwise(move || {
                                        empty_state("暂无设备", "加入的设备会显示在这里。", p)
                                    }),
                                )
                            },
                        ))
                        .child(when(
                            move || online.with(|rows| !rows.is_empty()),
                            move || {
                                let callbacks = online_callbacks.clone();
                                view()
                                    .flex_col()
                                    .gap(px(10.0))
                                    .child(section_header("当前设备", None, p))
                                    .child(view().grid().grid_cols(columns).gap(px(14.0)).child(
                                        each(
                                            online,
                                            |row| row.device.id.clone(),
                                            move |row, _| device_card(row, &callbacks, p),
                                        ),
                                    ))
                            },
                        ))
                        .child(when(
                            move || other.with(|rows| !rows.is_empty()),
                            move || {
                                let callbacks = callbacks.clone();
                                view()
                                    .flex_col()
                                    .gap(px(10.0))
                                    .child(section_header("连接未就绪", None, p))
                                    .child(each(
                                        other,
                                        |row| row.device.id.clone(),
                                        move |row, _| device_row(row, &callbacks, p),
                                    ))
                            },
                        )),
                ),
        )
        .into_element()
}

fn columns_for_width(width: f32) -> u16 {
    // This surface switches at 1100, before the shell's wide-tier breakpoint.
    if width >= 1100.0 {
        3
    } else {
        ViewportTier::from_width(width).grid_cols() as u16
    }
}

fn search_field(search: Signal<String>, has_query: Memo<bool>, p: UiPalette) -> View {
    view()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .w(px(224.0))
        .max_w(relative(1.0))
        .px(px(8.0))
        .rounded(px(8.0))
        .border_1()
        .border_color(p.border_strong)
        .bg(p.bg_card)
        .child(icon_view(UiIcon::Search, 14.0, p.text_3))
        .child(
            input()
                .label("搜索设备")
                .placeholder("搜索设备名称或节点 ID")
                .value(move || search.get())
                .on_change(move |value: &str| search.set(value.to_owned()))
                .h(px(34.0))
                .min_w(px(0.0))
                .flex_1(),
        )
        .child(when(has_query, move || {
            labeled_icon_button(
                UiIcon::Close,
                "清除搜索内容",
                move || search.set(String::new()),
                p,
            )
        }))
}

fn approval_strip(
    state: Signal<Snapshot>,
    request: ReadSignal<PendingRequest>,
    dispatch: Rc<dyn Fn(Action)>,
    p: UiPalette,
) -> View {
    let available = computed(move || state.with(|s| host_ready(s) && s.administrator));
    let approve = dispatch.clone();
    let decide = move |approve| {
        request.with_untracked(|request| {
            Action::Decide(request.applicant.clone(), request.id.clone(), approve)
        })
    };
    card(p)
        .bg(p.accent_soft)
        .border_color(p.accent_border)
        .child(section_header("入网申请", None, p))
        .child(text(move || {
            request.with(|request| {
                format!(
                    "设备 {} 请求加入",
                    request.display_name.as_deref().unwrap_or("未命名设备")
                )
            })
        }))
        .child(node_id_text(
            move || request.with(|request| canonical_id(&request.applicant)),
            p,
        ))
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .gap(px(8.0))
                .child(
                    action_button(
                        "批准加入",
                        ButtonVariant::Primary,
                        true,
                        move || approve(decide(true)),
                        p,
                    )
                    .disabled(move || !available.get()),
                )
                .child(
                    action_button(
                        "拒绝",
                        ButtonVariant::Danger,
                        true,
                        move || dispatch(decide(false)),
                        p,
                    )
                    .disabled(move || !available.get()),
                ),
        )
}

#[cfg(any(windows, test, not(feature = "host-runtime")))]
fn inbound_strip(
    state: Signal<Snapshot>,
    offer: ReadSignal<InboundFileOffer>,
    callbacks: DevicesCallbacks,
    p: UiPalette,
) -> View {
    let approve = callbacks.actions.dispatch.clone();
    let reject = callbacks.actions.dispatch;
    let details = callbacks.show_inbound_offer;
    let available = computed(move || state.with(network_available));
    let decision = move |approve| {
        Action::Files(crate::shares::Action::Decide {
            task: offer.with_untracked(|offer| offer.task_id.clone()),
            approve,
        })
    };
    card(p)
        .border_color(p.accent_border)
        .child(section_header("待接收文件", None, p))
        .child(text(move || {
            offer.with(|offer| {
                let sender = state.with(|s| crate::peer_label(&s.devices, &offer.peer_id));
                format!(
                    "{} · 来自设备 {sender} · {} 字节",
                    offer.name, offer.size_bytes
                )
            })
        }))
        .child(
            text(move || {
                offer.with(|offer| {
                    offer.save_destination.as_ref().map_or_else(
                        || "接收目录尚未报告".to_owned(),
                        |path| format!("接收目录 · {path}"),
                    )
                })
            })
            .text_color(p.text_2),
        )
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .gap(px(8.0))
                .child(
                    action_button(
                        "接收保存",
                        ButtonVariant::Primary,
                        true,
                        move || approve(decision(true)),
                        p,
                    )
                    .disabled(move || !available.get()),
                )
                .child(
                    action_button(
                        "拒收",
                        ButtonVariant::Danger,
                        true,
                        move || reject(decision(false)),
                        p,
                    )
                    .disabled(move || !available.get()),
                )
                .child(action_button(
                    "详情",
                    ButtonVariant::Secondary,
                    true,
                    move || offer.with_untracked(|offer| details(offer)),
                    p,
                )),
        )
}

#[derive(Clone, PartialEq)]
struct DeviceCardState {
    device: Device,
    label: String,
    current: bool,
    online: bool,
    connection: String,
    tone: Option<Tone>,
    default_deny: bool,
    active_forwards: usize,
    can_view: bool,
    can_send: bool,
}

fn device_card_state(snapshot: &Snapshot, device: &Device) -> DeviceCardState {
    let (connection, online, tone) = device_connection(snapshot, device);
    let id = device.id.parse::<NodeId>().ok();
    let features = snapshot.host_features.as_ref();
    let default_deny = if device.own {
        features
            .and_then(|features| features.local_acl.as_ref())
            .is_some_and(|acl| {
                !acl.services.is_empty()
                    && !acl.services.iter().any(|row| {
                        row.supported
                            && row.enabled
                            && row.peer_rules.values().any(|&allowed| allowed)
                    })
            })
    } else {
        id.is_some_and(|id| {
            features
                .and_then(|features| features.remote_acl.as_ref())
                .is_some_and(|acl| {
                    !acl.services
                        .iter()
                        .any(|row| row.provider == id && row.allowed)
                })
        })
    };
    let active_forwards = features
        .and_then(|features| features.forward_rules.as_ref())
        .map_or(0, |rules| {
            rules
                .iter()
                .filter(|rule| device.own || Some(rule.peer) == id)
                .count()
        });
    DeviceCardState {
        device: device.clone(),
        label: if device.own && device.display_name.is_none() {
            device_name(device)
        } else {
            crate::peer_label(&snapshot.devices, &device.id)
        },
        current: device.own || online,
        online,
        connection,
        tone,
        default_deny,
        active_forwards,
        can_view: remote_action_available(snapshot, device, AclService::DesktopStream),
        can_send: remote_action_available(snapshot, device, AclService::Files),
    }
}

fn device_card(
    row: ReadSignal<DeviceCardState>,
    callbacks: &DevicesCallbacks,
    p: UiPalette,
) -> View {
    card(p)
        .min_w(px(0.0))
        .justify_between()
        .child(card_identity(row, p))
        .child(card_tags(row, p))
        .child(card_actions(row, callbacks, p))
}

fn device_row(
    row: ReadSignal<DeviceCardState>,
    callbacks: &DevicesCallbacks,
    p: UiPalette,
) -> View {
    card(p)
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .child(card_identity(row, p))
        .child(card_tags(row, p))
        .child(card_actions(row, callbacks, p))
}

fn card_identity(row: ReadSignal<DeviceCardState>, p: UiPalette) -> View {
    view()
        .flex_row()
        .items_center()
        .min_w(px(0.0))
        .gap(px(10.0))
        .child(dynamic(move || {
            row.with(|row| device_mark(row.device.own, row.tone, p))
        }))
        .child(
            view()
                .flex_col()
                .min_w(px(0.0))
                .gap(px(2.0))
                .child(
                    text(move || row.with(|row| row.label.clone()))
                        .font_weight(FontWeight::SEMIBOLD)
                        .truncate(),
                )
                .child(
                    text(move || row.with(|row| row.connection.clone()))
                        .text_size(px(12.0))
                        .text_color(p.text_2),
                ),
        )
}

fn card_tags(row: ReadSignal<DeviceCardState>, p: UiPalette) -> View {
    let active = computed(move || row.with(|row| row.active_forwards));
    view()
        .flex_row()
        .flex_wrap()
        .gap(px(6.0))
        .child(when(
            move || row.with(|row| row.device.own),
            move || badge("本机", Tone::Blue, p),
        ))
        .child(when(
            move || row.with(|row| row.default_deny),
            move || badge("默认未共享", Tone::Neutral, p),
        ))
        .child(dynamic(move || {
            let active = active.get();
            (active > 0).then(|| badge(format!("{active} 项转发监听中"), Tone::Blue, p))
        }))
}

fn card_actions(
    row: ReadSignal<DeviceCardState>,
    callbacks: &DevicesCallbacks,
    p: UiPalette,
) -> View {
    let open = callbacks.open_detail.clone();
    let manage = callbacks.open_detail.clone();
    let actions = callbacks.actions.clone();
    view()
        .flex_row()
        .flex_wrap()
        .gap(px(6.0))
        .child(
            when(
                move || row.with(|row| row.device.own),
                move || {
                    let manage = manage.clone();
                    view()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(6.0))
                        .child(action_button(
                            "管理服务 ›",
                            ButtonVariant::Primary,
                            true,
                            move || {
                                manage(
                                    row.with_untracked(|row| row.device.id.clone()),
                                    DeviceDetailTab::LocalServices,
                                )
                            },
                            p,
                        ))
                },
            )
            .otherwise(move || {
                let view_available = computed(move || row.with(|row| row.can_view));
                let file_available = computed(move || row.with(|row| row.can_send));
                let has_viewer = actions.view_desktop.is_some();
                view()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(6.0))
                    .child(actions.view_desktop.clone().map(|view| {
                        action_button(
                            "看桌面",
                            ButtonVariant::Primary,
                            true,
                            move || view(row.with_untracked(|row| row.device.id.clone())),
                            p,
                        )
                        .disabled(move || !view_available.get())
                    }))
                    .child(dynamic({
                        let send_files = actions.send_files.clone();
                        move || {
                            let primary = !has_viewer || !view_available.get();
                            send_files.clone().map(|send_files| {
                                let variant = if primary {
                                    ButtonVariant::Primary
                                } else {
                                    ButtonVariant::Secondary
                                };
                                action_button(
                                    "发文件",
                                    variant,
                                    true,
                                    move || {
                                        send_files(row.with_untracked(|row| row.device.id.clone()))
                                    },
                                    p,
                                )
                                .disabled(move || !file_available.get())
                            })
                        }
                    }))
            }),
        )
        .child(action_button(
            "详情 ›",
            ButtonVariant::Ghost,
            true,
            move || {
                open(
                    row.with_untracked(|row| row.device.id.clone()),
                    DeviceDetailTab::Overview,
                )
            },
            p,
        ))
}

fn matches_device(device: &Device, folded_query: &str) -> bool {
    folded_query.is_empty()
        || device_name(device).to_lowercase().contains(folded_query)
        || device.id.to_lowercase().contains(folded_query)
        || canonical_id(&device.id).contains(folded_query)
}

pub(super) fn device_name(device: &Device) -> String {
    device.display_name.clone().unwrap_or_else(|| {
        if device.own {
            "本机".to_owned()
        } else {
            "未命名设备".to_owned()
        }
    })
}

pub(super) fn canonical_id(id: &str) -> String {
    id.parse::<NodeId>()
        .map_or_else(|_| id.to_owned(), |id| id.to_string())
}

pub(super) fn node_id_text(id: impl Fn() -> String + 'static, p: UiPalette) -> Text {
    text(move || format!("节点 ID：{}", grouped_node_id(&id())))
        .text_size(px(12.0))
        .text_color(p.text_2)
}

pub(super) fn device_mark(own: bool, tone: Option<Tone>, p: UiPalette) -> View {
    // Device currently has no OS/form-factor field. Use the host icon only
    // where it is known, and a neutral device glyph for remote peers.
    let icon = if own {
        if cfg!(target_os = "android") {
            UiIcon::Mobile
        } else if cfg!(target_arch = "wasm32") {
            UiIcon::Cloud
        } else {
            UiIcon::Desktop
        }
    } else {
        UiIcon::Devices
    };
    view()
        .relative()
        .size(px(40.0))
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .rounded(px(10.0))
        .bg(if own { p.accent_soft } else { p.bg_subtle })
        .child(icon_view(icon, 20.0, if own { p.accent } else { p.text_2 }))
        .child(
            view()
                .absolute()
                .bottom(px(-1.0))
                .right(px(-1.0))
                .p(px(2.0))
                .rounded_full()
                .bg(p.bg_card)
                .child(status_dot(tone, p)),
        )
}

pub(super) fn labeled_icon_button(
    icon: UiIcon,
    label: &'static str,
    on_press: impl Fn() + 'static,
    p: UiPalette,
) -> View {
    view()
        .role(AccessibilityRole::Button)
        .label(label)
        .on_press(on_press)
        .size(px(34.0))
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .rounded(px(9.0))
        .hover(|style| style.bg(p.bg_hover))
        .active(|style| style.opacity(0.85))
        .focus_visible(|style| style.outline(px(2.0)).outline_color(p.accent))
        .child(icon_view(icon, 18.0, p.text_2))
}

pub(super) fn host_ready(snapshot: &Snapshot) -> bool {
    snapshot.stage == Stage::Ready
        && !matches!(
            &snapshot.runtime_mode,
            RuntimeMode::ServiceAttached {
                pipe_connected: false,
                ..
            }
        )
}

pub(super) fn network_available(snapshot: &Snapshot) -> bool {
    host_ready(snapshot) && !snapshot.network_paused
}

pub(super) fn device_connection(
    snapshot: &Snapshot,
    device: &Device,
) -> (String, bool, Option<Tone>) {
    if snapshot.network_paused {
        return ("联网已暂停".to_owned(), false, Some(Tone::Amber));
    }
    if !host_ready(snapshot) {
        return ("节点连接不可用".to_owned(), false, None);
    }
    if device.own {
        return ("在线".to_owned(), true, Some(Tone::Green));
    }
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    {
        let route = snapshot
            .links
            .peer_route_label(&device.id, &snapshot.devices);
        let connected = route != "当前无连接";
        let tone = if !connected {
            None
        } else if route == "未选中路径" {
            Some(Tone::Amber)
        } else {
            Some(Tone::Green)
        };
        (route, tone == Some(Tone::Green), tone)
    }
    #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
    {
        ("链路状态未报告".to_owned(), false, None)
    }
}

pub(super) fn remote_action_available(
    snapshot: &Snapshot,
    device: &Device,
    service: AclService,
) -> bool {
    if device.own || !network_available(snapshot) {
        return false;
    }
    let Ok(peer) = device.id.parse::<NodeId>() else {
        return false;
    };
    snapshot
        .host_features
        .as_ref()
        .and_then(|features| features.remote_acl.as_ref())
        .is_some_and(|acl| {
            acl.services.iter().any(|row| {
                row.provider == peer
                    && row.service == service
                    && row.allowed
                    && row.supported == Some(true)
                    && row.enabled == Some(true)
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_exact_grid_breakpoints() {
        for (width, columns) in [(779.9, 1), (780.0, 2), (1099.9, 2), (1100.0, 3)] {
            assert_eq!(columns_for_width(width), columns);
        }
    }

    #[test]
    fn searches_name_and_full_id() {
        let device = Device {
            id: "0123abcd".repeat(8),
            display_name: Some("工作 Laptop".into()),
            own: false,
            administrator: false,
        };
        assert!(matches_device(&device, &"LAPTOP".to_lowercase()));
        assert!(matches_device(&device, &"ABCD0123".to_lowercase()));
        assert!(!matches_device(&device, "server"));
    }
}

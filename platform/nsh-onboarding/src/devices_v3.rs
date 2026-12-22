//! Devices home. The host owns view state, navigation and native picker/viewer entry points.

use std::{collections::BTreeMap, rc::Rc};

use miocube_types::NodeId;
use nsh_base::{ButtonElement, input};
use nsh_core::prelude::*;

use crate::node::virtual_network_key;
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
    #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
    pub show_inbound_offer: Rc<dyn Fn(&InboundFileOffer)>,
    pub add_or_share: Option<Rc<dyn Fn()>>,
}

/// Keep these signals in the shell owner so detail navigation preserves search and scroll.
#[derive(Clone, Copy)]
pub struct DevicesHomeState {
    /// Logical window width, not physical pixels.
    pub width: Signal<f32>,
    /// Logical window height, not physical pixels.
    pub height: Signal<f32>,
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
            let index = CardIndex::new(snapshot);
            let mut rows: Vec<_> = snapshot
                .devices
                .iter()
                .map(|device| Rc::new(index.card(snapshot, device)))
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
    let other_count = computed(move || other.with(Vec::len));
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
                .px(px(24.0))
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
                                .text_size(px(17.5))
                                .text_color(p.text_1)
                                .font_weight(FontWeight::SEMIBOLD),
                        )
                        .child(
                            text(move || {
                                let count = devices
                                    .with(|rows| rows.iter().filter(|row| row.online).count());
                                format!("{count} 台在线")
                            })
                            .text_size(px(12.5))
                            .text_color(p.text_3),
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
                            action_button_sm(
                                "添加 / 分享",
                                ButtonVariant::Primary,
                                p,
                                move || add(),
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
                                #[cfg(any(
                                    windows,
                                    target_os = "android",
                                    test,
                                    not(feature = "host-runtime")
                                ))]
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
                                #[cfg(not(any(
                                    windows,
                                    target_os = "android",
                                    test,
                                    not(feature = "host-runtime")
                                )))]
                                {
                                    let _ = (inbound, callbacks);
                                    Vec::<AnyElement>::new()
                                }
                            }),
                        )
                        .child(when(
                            move || matching.with(|rows| rows.is_empty()),
                            move || {
                                when(has_query, move || {
                                    card(p)
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(
                                            empty_state(
                                                "未找到匹配…",
                                                "试试设备名称或节点 ID。",
                                                p,
                                            )
                                            .py(px(4.0)),
                                        )
                                        .child(action_button_sm(
                                            "清空搜索",
                                            ButtonVariant::Secondary,
                                            p,
                                            move || home.search.set(String::new()),
                                        ))
                                })
                                .otherwise(move || {
                                    empty_state("暂无设备", "加入的设备会显示在这里。", p)
                                })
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
                                    .child(row_list(p).child(each(
                                        other,
                                        |row| row.device.id.clone(),
                                        move |row, i| {
                                            device_row(row, i, other_count, &callbacks, p)
                                        },
                                    )))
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
        .w(px(220.0))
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
                .h(px(crate::ui_kit::control_height(34.0)))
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
    knock_bar(Tone::Amber, p)
        .child(
            view()
                .flex_col()
                .flex_1()
                .min_w(px(170.0))
                .gap(px(2.0))
                .child(
                    text(move || {
                        request.with(|request| {
                            format!(
                                "设备 {} 请求加入",
                                request.display_name.as_deref().unwrap_or("未命名设备")
                            )
                        })
                    })
                    .text_size(px(12.5))
                    .font_weight(FontWeight::SEMIBOLD),
                )
                .child(node_id_text(
                    move || request.with(|request| canonical_id(&request.applicant)),
                    p,
                )),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(
                    action_button_sm("批准加入", ButtonVariant::Primary, p, move || {
                        approve(decide(true))
                    })
                    .disabled(move || !available.get()),
                )
                .child(
                    action_button_sm("拒绝", ButtonVariant::Secondary, p, move || {
                        dispatch(decide(false))
                    })
                    .disabled(move || !available.get()),
                ),
        )
}

#[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
pub(super) fn inbound_decision(offer: &InboundFileOffer, approve: bool) -> Action {
    Action::Files(crate::shares::Action::Decide {
        task: offer.task_id.clone(),
        approve,
    })
}

#[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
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
    let decision = move |approve| offer.with_untracked(|offer| inbound_decision(offer, approve));
    knock_bar(Tone::Accent, p)
        .child(
            view()
                .flex_col()
                .flex_1()
                .min_w(px(170.0))
                .gap(px(2.0))
                .child(
                    text(move || {
                        offer.with(|offer| {
                            let sender =
                                state.with(|s| crate::peer_label(&s.devices, &offer.peer_id));
                            format!(
                                "{} · 来自设备 {sender} · {} 字节",
                                offer.name, offer.size_bytes
                            )
                        })
                    })
                    .text_size(px(12.5))
                    .font_weight(FontWeight::SEMIBOLD),
                )
                .child(
                    text(move || {
                        offer.with(|offer| {
                            offer.save_destination.as_ref().map_or_else(
                                || {
                                    #[cfg(target_os = "android")]
                                    {
                                        "同意后先私有接收，再发布到系统下载".to_owned()
                                    }
                                    #[cfg(not(target_os = "android"))]
                                    {
                                        "接收目录尚未报告".to_owned()
                                    }
                                },
                                |path| format!("接收目录 · {path}"),
                            )
                        })
                    })
                    .text_size(px(12.0))
                    .text_color(p.text_2),
                ),
        )
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(6.0))
                .child(
                    action_button_sm("接收保存", ButtonVariant::Primary, p, move || {
                        approve(decision(true))
                    })
                    .disabled(move || !available.get()),
                )
                .child(
                    action_button_sm("拒收", ButtonVariant::Secondary, p, move || {
                        reject(decision(false))
                    })
                    .disabled(move || !available.get()),
                )
                .child(action_button_xs(
                    "详情",
                    ButtonVariant::Ghost,
                    p,
                    move || offer.with_untracked(|offer| details(offer)),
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
    virtual_addresses: Option<DeviceVirtualAddresses>,
    tone: Option<Tone>,
    default_deny: bool,
    active_forwards: usize,
    can_view: bool,
    can_send: bool,
}

#[derive(Default)]
struct Access {
    allowed: bool,
    view: bool,
    send: bool,
}

#[derive(Default)]
struct CardIndex {
    names: BTreeMap<String, usize>,
    routes: BTreeMap<NodeId, String>,
    access: BTreeMap<NodeId, Access>,
    forwards: BTreeMap<NodeId, usize>,
    addresses: BTreeMap<miocube_types::VerifyingKeyId, DeviceVirtualAddresses>,
}

impl CardIndex {
    fn new(snapshot: &Snapshot) -> Self {
        let mut index = Self::default();
        for device in &snapshot.devices {
            if let Some(name) = &device.display_name {
                *index.names.entry(name.to_ascii_lowercase()).or_default() += 1;
            }
        }
        #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
        {
            let labels = snapshot
                .devices
                .iter()
                .filter_map(|device| Some((device.id.parse().ok()?, index.peer_name(device))))
                .collect();
            index.routes = snapshot.links.card_routes(&labels);
        }
        if let Some(features) = &snapshot.host_features {
            if let Some(acl) = &features.remote_acl {
                for row in &acl.services {
                    let access = index.access.entry(row.provider).or_default();
                    access.allowed |= row.allowed;
                    if row.allowed && row.supported == Some(true) && row.enabled == Some(true) {
                        access.view |= row.service == AclService::DesktopStream;
                        access.send |= row.service == AclService::Files;
                    }
                }
            }
            if let Some(rules) = &features.forward_rules {
                for rule in rules {
                    *index.forwards.entry(rule.peer).or_default() += 1;
                }
            }
        }
        if !snapshot.guest_mode
            && network_available(snapshot)
            && let Some(status) = &snapshot.virtual_network
        {
            for peer in &status.peers {
                if peer.conflict_unresolved || peer.ipv4.is_some() || peer.ipv6.is_some() {
                    index.addresses.insert(
                        peer.peer,
                        DeviceVirtualAddresses {
                            ipv4: peer.ipv4.clone(),
                            ipv6: peer.ipv6.clone(),
                            conflict: peer.conflict_unresolved,
                            stale: snapshot.virtual_network_stale,
                        },
                    );
                }
            }
        }
        index
    }

    fn peer_name(&self, device: &Device) -> String {
        match &device.display_name {
            None => format!("未命名设备 · {}", crate::short_id(&device.id)),
            Some(name)
                if self
                    .names
                    .get(&name.to_ascii_lowercase())
                    .copied()
                    .unwrap_or(0)
                    > 1 =>
            {
                format!("{name} · {}", crate::short_id(&device.id))
            }
            Some(name) => name.clone(),
        }
    }

    fn card(&self, snapshot: &Snapshot, device: &Device) -> DeviceCardState {
        let id = device.id.parse::<NodeId>().ok();
        let route = id.and_then(|key| self.routes.get(&key));
        let (connection, online, tone) = connection_with_route(snapshot, device, || {
            route.cloned().unwrap_or_else(|| "当前无连接".into())
        });
        let access = id.and_then(|id| self.access.get(&id));
        let available = !device.own && network_available(snapshot);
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
            id.is_some()
                && features.and_then(|f| f.remote_acl.as_ref()).is_some()
                && !access.is_some_and(|a| a.allowed)
        };
        let active_forwards = if device.own {
            features
                .and_then(|f| f.forward_rules.as_ref())
                .map_or(0, Vec::len)
        } else {
            id.and_then(|id| self.forwards.get(&id).copied())
                .unwrap_or_default()
        };
        let label = if device.own && device.display_name.is_none() {
            device_name(device)
        } else {
            self.peer_name(device)
        };
        DeviceCardState {
            device: device.clone(),
            label,
            current: device.own || online,
            online,
            connection,
            virtual_addresses: if device.own {
                device_virtual_addresses(snapshot, device)
            } else {
                virtual_network_key(&device.id)
                    .ok()
                    .and_then(|key| self.addresses.get(&key).cloned())
            },
            tone,
            default_deny,
            active_forwards,
            can_view: available && access.is_some_and(|a| a.view),
            can_send: available && access.is_some_and(|a| a.send),
        }
    }
}

#[cfg(test)]
fn device_card_state(snapshot: &Snapshot, device: &Device) -> DeviceCardState {
    CardIndex::new(snapshot).card(snapshot, device)
}

fn device_card(
    row: ReadSignal<Rc<DeviceCardState>>,
    callbacks: &DevicesCallbacks,
    p: UiPalette,
) -> View {
    card(p)
        .min_w(px(0.0))
        .justify_between()
        .child(card_identity(row, p))
        .child(card_actions(row, callbacks, p))
}

fn device_row(
    row: ReadSignal<Rc<DeviceCardState>>,
    index: ReadSignal<usize>,
    count: Memo<usize>,
    callbacks: &DevicesCallbacks,
    p: UiPalette,
) -> View {
    // Bind the divider, not the row: appending a peer must preserve the existing controls.
    row_item(p, false)
        .border_b(move || {
            px(if index.get() + 1 < count.get() {
                1.0
            } else {
                0.0
            })
        })
        .border_color(p.border)
        .opacity(0.78)
        .child(card_identity(row, p))
        .child(detail_link(row, callbacks, p))
}

fn card_identity(row: ReadSignal<Rc<DeviceCardState>>, p: UiPalette) -> View {
    let identity = view()
        .flex_col()
        .flex_1()
        .min_w(px(0.0))
        .gap(px(2.0))
        .child(
            text(move || row.with(|row| row.label.clone()))
                .text_size(px(14.5))
                .font_weight(FontWeight::SEMIBOLD)
                .w_full()
                .min_w(px(0.0))
                .truncate(),
        )
        .child(dynamic(move || {
            row.with(|row| {
                (!row.device.own && row.online)
                    .then(|| badge(&row.connection, Tone::Green, p).max_w(relative(1.0)))
            })
        }))
        .child(
            view()
                .flex_row()
                .min_w(px(0.0))
                .w_full()
                .flex_wrap()
                .items_center()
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
                    row.with(|row| {
                        (row.active_forwards > 0).then(|| {
                            badge(
                                format!("{} 项转发监听中", row.active_forwards),
                                Tone::Blue,
                                p,
                            )
                        })
                    })
                }))
                .child(when(
                    move || row.with(|row| !row.current),
                    move || {
                        text(move || row.with(|row| row.connection.clone()))
                            .text_size(px(12.0))
                            .text_color(p.text_2)
                    },
                )),
        )
        .child(when(
            move || row.with(|row| row.device.own),
            move || {
                text(move || row.with(|row| row.connection.clone()))
                    .text_size(px(12.0))
                    .text_color(p.text_2)
            },
        ));
    let identity = identity.child(dynamic(move || {
        row.with(|row| {
            row.virtual_addresses.as_ref().map(|addresses| {
                view()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(6.0))
                    .child(addresses.preferred_address().map(|ip| {
                        text(ip.to_owned())
                            .font_family("monospace")
                            .text_size(px(11.0))
                            .text_color(p.text_3)
                    }))
                    .child(addresses.conflict.then(|| badge("IP 冲突", Tone::Amber, p)))
                    .child(addresses.stale.then(|| badge("上次读取", Tone::Neutral, p)))
            })
        })
    }));
    view()
        .flex_row()
        .items_center()
        .max_w(relative(1.0))
        .min_w(px(0.0))
        .gap(px(10.0))
        .child(dynamic(move || {
            row.with(|row| device_mark(row.device.own, row.tone, p))
        }))
        .child(identity)
}

fn detail_link(
    row: ReadSignal<Rc<DeviceCardState>>,
    callbacks: &DevicesCallbacks,
    p: UiPalette,
) -> ButtonElement {
    let open = callbacks.open_detail.clone();
    link_button("详情 ›", p.text_2, p, move || {
        open(
            row.with_untracked(|row| row.device.id.clone()),
            DeviceDetailTab::Overview,
        )
    })
}

fn card_actions(
    row: ReadSignal<Rc<DeviceCardState>>,
    callbacks: &DevicesCallbacks,
    p: UiPalette,
) -> View {
    let manage = callbacks.open_detail.clone();
    let actions = callbacks.actions.clone();
    let peer = move || row.with_untracked(|row| row.device.id.clone());
    view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .pt(px(10.0))
        .border_t_1()
        .border_color(p.border)
        .child(
            when(
                move || row.with(|row| row.device.own),
                move || {
                    let manage = manage.clone();
                    action_button_sm("管理服务 ›", ButtonVariant::Secondary, p, move || {
                        manage(peer(), DeviceDetailTab::LocalServices)
                    })
                },
            )
            .otherwise(move || {
                remote_buttons(
                    &actions,
                    peer,
                    move || row.with(|row| row.can_view),
                    move || row.with(|row| row.can_send),
                    p,
                )
            }),
        )
        .child(detail_link(row, callbacks, p))
}

pub(super) fn remote_buttons(
    actions: &DeviceActions,
    peer: impl Fn() -> String + Clone + 'static,
    can_view: impl Fn() -> bool + 'static,
    can_send: impl Fn() -> bool + 'static,
    p: UiPalette,
) -> View {
    let desktop_peer = peer.clone();
    view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(6.0))
        .child(actions.view_desktop.clone().map(|view| {
            action_button_sm("看桌面", ButtonVariant::Primary, p, move || {
                view(desktop_peer())
            })
            .disabled(move || !can_view())
        }))
        .child(actions.send_files.clone().map(|send| {
            action_button_sm("发文件", ButtonVariant::Secondary, p, move || {
                send(peer())
            })
            .disabled(move || !can_send())
        }))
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
        .size(px(crate::ui_kit::control_height(34.0)))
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

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct DeviceVirtualAddresses {
    pub ipv4: Option<String>,
    pub ipv6: Option<String>,
    pub conflict: bool,
    pub stale: bool,
}

impl DeviceVirtualAddresses {
    fn preferred_address(&self) -> Option<&str> {
        self.ipv4.as_deref().or(self.ipv6.as_deref())
    }
}

pub(super) fn device_virtual_addresses(
    snapshot: &Snapshot,
    device: &Device,
) -> Option<DeviceVirtualAddresses> {
    if snapshot.guest_mode || !network_available(snapshot) {
        return None;
    }
    let status = snapshot.virtual_network.as_ref()?;
    let addresses = if device.own {
        DeviceVirtualAddresses {
            ipv4: status.local_ipv4.clone(),
            ipv6: status.local_ipv6.clone(),
            conflict: status.local_conflict_unresolved,
            stale: snapshot.virtual_network_stale,
        }
    } else {
        let id = virtual_network_key(&device.id).ok()?;
        let peer = status.peers.iter().find(|peer| peer.peer == id)?;
        DeviceVirtualAddresses {
            ipv4: peer.ipv4.clone(),
            ipv6: peer.ipv6.clone(),
            conflict: peer.conflict_unresolved,
            stale: snapshot.virtual_network_stale,
        }
    };
    (addresses.conflict || addresses.ipv4.is_some() || addresses.ipv6.is_some())
        .then_some(addresses)
}

pub(super) fn device_connection(
    snapshot: &Snapshot,
    device: &Device,
) -> (String, bool, Option<Tone>) {
    connection_with_route(snapshot, device, || {
        #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
        return snapshot
            .links
            .peer_route_label(&device.id, &snapshot.devices);
        #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
        unreachable!()
    })
}

fn connection_with_route(
    snapshot: &Snapshot,
    device: &Device,
    route: impl FnOnce() -> String,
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
    #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
    {
        let route = route();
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
    #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
    {
        let _ = route;
        ("链路状态未报告".to_owned(), false, None)
    }
}

pub(super) fn remote_action_available(
    snapshot: &Snapshot,
    device: &Device,
    service: AclService,
) -> bool {
    if snapshot.guest_mode || device.own || !network_available(snapshot) {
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
    fn unnamed_peer_and_relay_badges_fit_the_identity_column() {
        use nsh_core::{ApproxTextEngine, Core, MountItem, Points, Size, element};

        #[component]
        fn Header() -> impl IntoElement {
            let peer = Device {
                id: NodeId::from_bytes([7; 32]).to_string(),
                display_name: None,
                own: false,
                administrator: false,
            };
            let mut row = device_card_state(&Snapshot::default(), &peer);
            row.online = true;
            row.current = true;
            row.connection = "中继 · 238 ms".into();
            row.default_deny = true;
            view().flex_row().child(card_identity(
                signal(Rc::new(row)).read_only(),
                UiPalette::light(),
            ))
        }

        for width in [176.0, 248.0] {
            let mut core = Core::new(ApproxTextEngine, Size::new(Points(width), Points(300.0)));
            core.set_content_culling(false);
            core.mount_root(&element::Root::of::<Header>());
            let mounted = core.commit().unwrap();
            for label in ["中继 · 238 ms", "默认未共享"] {
                let text_id = mounted
                    .items
                    .iter()
                    .find_map(|item| match item {
                        MountItem::Text { id, text, .. } if text.text == label => Some(*id),
                        _ => None,
                    })
                    .unwrap();
                let badge = mounted
                    .items
                    .iter()
                    .find_map(|item| match item {
                        MountItem::Insert { parent, child, .. } if *child == text_id => {
                            Some(*parent)
                        }
                        _ => None,
                    })
                    .unwrap();
                for id in [badge, text_id] {
                    let bounds = core.measure(id).unwrap();
                    assert!(bounds.frame.size.width.0 > 0.0);
                    assert!(
                        bounds.page.x.0 >= 0.0
                            && bounds.page.x.0 + bounds.frame.size.width.0 <= width + 0.5,
                        "{label}"
                    );
                }
            }
        }
    }

    #[test]
    fn peer_card_shows_the_available_address_and_reports_conflict_independently() {
        use miocube_types::{
            VerifyingKeyId,
            virtual_network::{
                LocalVipConflicts, OverlayProbeState, PeerVirtualIpDto, VirtualNetworkPoolDto,
                VirtualNetworkStatusDto,
            },
        };

        let peer = VerifyingKeyId::from_bytes([7; 32]);
        let device = Device {
            id: peer.to_string(),
            display_name: None,
            own: false,
            administrator: false,
        };
        let mut snapshot = Snapshot {
            stage: Stage::Ready,
            devices: vec![device.clone()],
            virtual_network: Some(VirtualNetworkStatusDto {
                supported: true,
                unsupported_reason: None,
                enabled: true,
                running: true,
                interface_name: Some("mio0".into()),
                mtu: 1280,
                pool: VirtualNetworkPoolDto {
                    ipv4_cidr: "100.64.0.0/10".into(),
                    ipv6_ula_cidr: "fd12:3456:789a::/48".into(),
                    is_custom: false,
                },
                local_ipv4: None,
                local_ipv6: None,
                local_conflict_unresolved: false,
                local_conflicts: LocalVipConflicts::default(),
                peers: vec![PeerVirtualIpDto {
                    peer,
                    alias: "test peer".into(),
                    ipv4: Some("100.64.1.7".into()),
                    ipv6: Some("fd12:3456:789a::7".into()),
                    conflict_unresolved: false,
                    online: true,
                }],
                routes: Vec::new(),
                local_physical_subnets: Vec::new(),
                active_conntrack_flows: 0,
                active_snat_flows: 0,
                can_edit_pool: false,
                can_manage_routes: true,
                guarantees_physical_precedence: true,
                overlay_probe_state: OverlayProbeState::Checked,
                pool_overlay_warnings: Vec::new(),
                can_manage_local: true,
                can_manage_pool: false,
                can_approve_routes: false,
                can_edit_remote_acl: false,
            }),
            ..Snapshot::default()
        };
        let card_addresses =
            |s: &Snapshot| device_card_state(s, &device).virtual_addresses.unwrap();
        let addresses = card_addresses(&snapshot);
        assert_eq!(addresses.preferred_address(), Some("100.64.1.7"));
        assert!(!addresses.conflict);
        assert!(!addresses.stale);

        for (ipv4, ipv6, expected) in [
            (None, Some("fd12:3456:789a::7"), Some("fd12:3456:789a::7")),
            (Some("100.64.1.7"), None, Some("100.64.1.7")),
            (None, None, None),
        ] {
            let peer = &mut snapshot.virtual_network.as_mut().unwrap().peers[0];
            peer.ipv4 = ipv4.map(str::to_owned);
            peer.ipv6 = ipv6.map(str::to_owned);
            peer.conflict_unresolved = true;
            let addresses = card_addresses(&snapshot);
            assert_eq!(addresses.preferred_address(), expected);
            assert!(addresses.conflict);
        }
        snapshot.virtual_network_stale = true;
        assert!(card_addresses(&snapshot).stale);
        snapshot.guest_mode = true;
        assert!(device_virtual_addresses(&snapshot, &device).is_none());
    }

    #[test]
    fn indexed_labels_preserve_duplicate_and_unnamed_peer_semantics() {
        let mut snapshot = Snapshot::default();
        for (i, name) in [Some("Laptop"), Some("LAPTOP"), Some("客厅"), None]
            .into_iter()
            .enumerate()
        {
            snapshot.devices.push(Device {
                id: NodeId::from_bytes([i as u8; 32]).to_string(),
                display_name: name.map(str::to_owned),
                own: false,
                administrator: false,
            });
        }
        let index = CardIndex::new(&snapshot);
        for device in &snapshot.devices {
            assert_eq!(
                index.card(&snapshot, device).label,
                crate::peer_label(&snapshot.devices, &device.id)
            );
        }
    }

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

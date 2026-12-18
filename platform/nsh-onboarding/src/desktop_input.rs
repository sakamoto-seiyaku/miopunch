#[cfg(feature = "host-runtime")]
use miocube_native::{
    desktop_input::{
        Arrangement, DesktopDragStatus, DesktopInputStatus, DesktopLayoutVersion, Placement,
    },
    native_client::ClientError,
};
#[cfg(not(feature = "host-runtime"))]
use miocube_types::desktop_input::{
    Arrangement, DesktopDragStatus, DesktopInputStatus, DesktopLayoutVersion, Placement,
};
use miocube_types::desktop_input::{DesktopInputEndReason, DesktopInputIssue, Edge, Point, Rect};
use nsh_base::{ButtonElement, button, input};
use nsh_core::{
    Color, PointerEvents,
    element::{AnyElement, ClaimRequest, ResponderEvent, TouchClaim, dynamic, each, when},
    prelude::*,
};
use tokio::sync::oneshot;

#[cfg(any(test, feature = "host-runtime"))]
use crate::diagnostics;
use crate::{
    Ui,
    diagnostics::{DiagnosticError, ServiceDiagnostic, ServiceSlot},
    node, peer_label,
    ui_icons::{UiIcon, icon_view},
    ui_kit::{
        ButtonVariant, RADIUS_LG, Tone, UiPalette, action_button_sm, badge, card,
        chip_toggle_button, inline_note, row_item, section_header, status_dot,
    },
};

const DESK_STAGE: Color = rgb(0xf8fafc).to_packed();
const LOCAL_TILE: Color = rgb(0xf7faff).to_packed();
const PAUSED_TILE: Color = rgb(0xfffdf5).to_packed();
const TILE_RADIUS: f32 = 11.0;

#[cfg_attr(not(feature = "host-runtime"), allow(dead_code))]
pub enum Action {
    Enable(bool),
    ForceRelease,
    Arrange {
        peer: String,
        edge: Edge,
        offset: i32,
    },
    Permit {
        peer: String,
        allowed: bool,
    },
    Refresh(String),
    Save {
        edit_session_id: u64,
        placements: Vec<Placement>,
        version: Option<DesktopLayoutVersion>,
        done: oneshot::Sender<Result<DesktopLayoutVersion, String>>,
    },
}

#[derive(Clone, Default, PartialEq)]
pub(crate) struct ViewState {
    input: DesktopInputStatus,
    error: Option<String>,
    latest_error: Option<DiagnosticError>,
}

impl ViewState {
    pub(crate) fn status(&self) -> &DesktopInputStatus {
        &self.input
    }

    #[cfg(all(windows, feature = "host-runtime"))]
    pub(crate) fn refresh_status(&mut self, input: DesktopInputStatus) {
        let mut next = Self {
            input,
            error: self.error.clone(),
            latest_error: None,
        };
        next.sync_error_from(self);
        *self = next;
    }

    #[cfg(feature = "host-runtime")]
    pub(crate) fn from_status(input: DesktopInputStatus, error: Option<String>) -> Self {
        Self {
            input,
            error,
            latest_error: None,
        }
    }

    #[cfg(feature = "host-runtime")]
    pub(crate) fn update_status(&mut self, update: Result<DesktopInputStatus, String>) {
        let mut next = match update {
            Ok(input) => Self::from_status(input, None),
            Err(error) => Self::from_status(self.input.clone(), Some(error)),
        };
        next.sync_error_from(self);
        *self = next;
    }

    #[cfg(test)]
    pub(crate) fn with_status(input: DesktopInputStatus) -> Self {
        let mut view = Self {
            input,
            ..Self::default()
        };
        view.sync_error_from(&Self::default());
        view
    }

    #[cfg(any(test, feature = "host-runtime"))]
    pub(crate) fn sync_error_from(&mut self, previous: &Self) {
        let current = self
            .error
            .clone()
            .or_else(|| {
                self.input
                    .drop_error
                    .as_ref()
                    .map(|_| "文件投放失败".into())
            })
            .or_else(|| {
                self.input
                    .handoff_issue
                    .map(|(_, issue)| issue_text(issue).into())
            })
            .or_else(|| {
                self.input
                    .last_reason
                    .filter(|reason| {
                        matches!(
                            reason,
                            DesktopInputEndReason::AckTimeout
                                | DesktopInputEndReason::Disconnected
                                | DesktopInputEndReason::MotionBlocked
                        )
                    })
                    .map(|reason| end_text(reason).into())
            });
        self.latest_error = diagnostics::sync_error(previous.latest_error.as_ref(), current);
    }

    fn control_text(&self, devices: &[node::Device]) -> String {
        if let Some(target) = self.input.controlling {
            if devices.is_empty() {
                return "正在控制对端".into();
            }
            format!(
                "正在控制对端 · {}",
                peer_label(devices, &target.to_string())
            )
        } else if let Some(controller) = self.input.controlled_by {
            if devices.is_empty() {
                return "正被对端控制".into();
            }
            format!(
                "正被对端控制 · {}",
                peer_label(devices, &controller.to_string())
            )
        } else if !self.input.capable {
            "不可用".into()
        } else if !self.input.enabled {
            "已关闭".into()
        } else if !self.input.available {
            "桌面未解锁".into()
        } else if self.input.arrangement.is_none() {
            "待命 · 未配置屏幕布局".into()
        } else if self.input.standby.is_empty() {
            if self.input.suspended_for_stream.is_empty() {
                "待命 · 等待对端连接".into()
            } else {
                "待命 · 暂无可越界对端".into()
            }
        } else {
            format!("待命 · {} 台对端就绪", self.input.standby.len())
        }
    }

    fn layout_text(&self, debug: bool) -> Option<String> {
        let (revision, _) = self.input.layout_version?;
        if !debug {
            return self
                .input
                .layout_pending_peers
                .map(|pending| match pending {
                    0 => "布局已同步".to_owned(),
                    _ => format!("{pending} 台待同步"),
                });
        }
        Some(match self.input.layout_pending_peers {
            Some(0) => format!("布局 v{revision} · 已同步"),
            Some(pending) => format!("布局 v{revision} · {pending} 台待同步"),
            None => format!("布局 v{revision}"),
        })
    }

    fn stream_suspension_text(&self, devices: &[node::Device]) -> Option<String> {
        let peers = &self.input.suspended_for_stream;
        if peers.is_empty() {
            return None;
        }
        let targets = if devices.is_empty() {
            format!("{} 台对端", peers.len())
        } else {
            peers
                .iter()
                .map(|peer| peer_label(devices, &peer.to_string()))
                .collect::<Vec<_>>()
                .join("、")
        };
        Some(format!("{targets} · 已因桌面串流暂停"))
    }

    fn drag_text(&self) -> String {
        match self.input.drag {
            DesktopDragStatus::Idle if self.input.drop_error.is_some() => "文件投放失败".into(),
            DesktopDragStatus::Idle => "无".into(),
            DesktopDragStatus::Hovering => "悬停，尚未传输".into(),
            DesktopDragStatus::Transferring(count) => format!("正在投放 {count} 组文件"),
        }
    }

    pub(crate) fn diagnostic(&self) -> ServiceDiagnostic {
        let mut status = self.control_text(&[]);
        if let Some(suspended) = self.stream_suspension_text(&[]) {
            status.push_str(" · ");
            status.push_str(&suspended);
        }
        if self.input.drag != DesktopDragStatus::Idle {
            status.push_str(&format!("（{}）", self.drag_text()));
        }
        if let Some(reason) = self.input.last_reason {
            status.push_str(&format!(" · 最近中断原因：{}", end_text(reason)));
        }
        ServiceDiagnostic {
            slot: ServiceSlot {
                name: "键鼠",
                status,
            },
            error: self.latest_error.clone(),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Panel {
    selected: Signal<Option<String>>,
    offset: Signal<String>,
    draft: Signal<Option<LayoutDraft>>,
    next_edit_session: Signal<u64>,
    drag: Signal<Option<LayoutDrag>>,
    canvas_width: Signal<f32>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct LayoutDraft {
    pub(crate) edit_session_id: u64,
    pub(crate) version: Option<DesktopLayoutVersion>,
    pub(crate) placements: Vec<Placement>,
}

pub(crate) fn reconcile_saved_draft(
    current: &mut Option<LayoutDraft>,
    submitted: &LayoutDraft,
    new_ver: DesktopLayoutVersion,
) {
    let Some(draft) = current.as_mut() else {
        return;
    };
    if draft.edit_session_id != submitted.edit_session_id {
        return;
    }
    if draft == submitted {
        *current = None;
    } else if draft.version == submitted.version {
        draft.version = Some(new_ver);
    }
}

#[derive(Clone, Copy, PartialEq)]
struct LayoutDrag {
    index: usize,
    node: [u8; 32],
    start: [f32; 2],
    delta: [f32; 2],
}

impl Panel {
    pub(crate) fn new() -> Self {
        Self {
            selected: signal(None),
            offset: signal(String::new()),
            draft: signal(None),
            next_edit_session: signal(0),
            drag: signal(None),
            canvas_width: signal(480.0),
        }
    }

    pub(crate) fn open(self, ui: Ui, snapshot: &node::Snapshot) {
        let status = &snapshot.desktop_input.input;
        let peer = self
            .selected
            .get_untracked()
            .filter(|id| snapshot.devices.iter().any(|d| !d.own && &d.id == id))
            .or_else(|| {
                status.arrangement.as_ref().and_then(|layout| {
                    layout
                        .placements()
                        .iter()
                        .map(|p| p.node.to_string())
                        .find(|id| snapshot.devices.iter().any(|d| !d.own && &d.id == id))
                })
            })
            .or_else(|| {
                snapshot
                    .devices
                    .iter()
                    .find(|d| !d.own)
                    .map(|d| d.id.clone())
            });
        if let Some(peer) = peer {
            self.selected.set(Some(peer.clone()));
            ui.send(node::Action::DesktopInput(Action::Refresh(peer)));
        }
    }

    pub(crate) fn render(self, ui: Ui) -> AnyElement {
        let p = UiPalette::light();
        let local = computed(move || {
            ui.state.with(|state| {
                state
                    .devices
                    .iter()
                    .find(|device| device.own)
                    .map(|device| device.id.clone())
            })
        });
        let peers = computed(move || {
            ui.state.with(|state| {
                state
                    .devices
                    .iter()
                    .filter(|device| !device.own)
                    .map(|device| device.id.clone())
                    .collect::<Vec<_>>()
            })
        });
        let active = computed(move || {
            let peers = peers.get();
            let saved = ui.state.with(|state| {
                state
                    .desktop_input
                    .input
                    .arrangement
                    .as_ref()
                    .and_then(|layout| {
                        layout
                            .placements()
                            .iter()
                            .map(|p| p.node.to_string())
                            .find(|id| peers.contains(id))
                    })
            });
            self.selected
                .get()
                .filter(|id| peers.contains(id))
                .or(saved)
                .or_else(|| peers.into_iter().next())
        });
        let editing = computed(move || self.draft.with(Option::is_some));
        let diagram = computed(move || {
            let peer = active.get();
            let local = local.get().and_then(|id| id.parse().ok());
            ui.state.with(|state| {
                let input = &state.desktop_input.input;
                let remote = peer.as_deref().and_then(|id| id.parse().ok());
                let layout = input.arrangement.as_ref().and_then(|layout| {
                    Some((
                        layout.desktop(local?)?.clone(),
                        layout.desktop(remote?)?.clone(),
                    ))
                });
                LayoutPreview {
                    peer_name: peer.as_deref().map(|id| peer_label(&state.devices, id)),
                    layout,
                    local: local.and_then(|id| input.display_sizes.get(&id).cloned()),
                    remote: remote.and_then(|id| input.display_sizes.get(&id).cloned()),
                    paused: remote.is_some_and(|id| input.suspended_for_stream.contains(&id)),
                }
            })
        });
        let initial_layout = move || {
            ui.state.with_untracked(|state| {
                let input = &state.desktop_input.input;
                let placements = input.arrangement.as_ref().map_or_else(
                    || {
                        local
                            .get_untracked()
                            .and_then(|id| {
                                let node = id.parse().ok()?;
                                let monitors = input.display_sizes.get(&node)?.clone();
                                (!monitors.is_empty()).then_some(vec![Placement {
                                    node,
                                    offset: Point::default(),
                                    monitors,
                                }])
                            })
                            .unwrap_or_default()
                    },
                    |layout| layout.placements().to_vec(),
                );
                let edit_session_id = self.next_edit_session.get_untracked().wrapping_add(1);
                self.next_edit_session.set(edit_session_id);
                LayoutDraft {
                    edit_session_id,
                    version: input.layout_version,
                    placements,
                }
            })
        };
        let can_edit = computed(move || {
            ui.state.with(|state| {
                let input = &state.desktop_input.input;
                input.arrangement.is_some()
                    || local
                        .get()
                        .and_then(|id| id.parse().ok())
                        .and_then(|id| input.display_sizes.get(&id))
                        .is_some_and(|monitors| !monitors.is_empty())
            })
        });

        let allowed = computed(move || {
            let peer = active.get().and_then(|id| id.parse().ok());
            ui.state.with(|state| {
                peer.is_some_and(|id| state.desktop_input.input.permitted_members.contains(&id))
            })
        });
        let version = computed(move || {
            ui.state
                .with(|state| state.desktop_input.layout_text(ui.developer_debug.get()))
        });

        view()
            .gap(px(14.0))
            .child(service_card(ui, p))
            .child(
                card(p)
                    .child(
                        view()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(section_header("屏幕摆放", None, p))
                            .child(dynamic(move || {
                                version.get().map(|label| badge(label, Tone::Blue, p))
                            })),
                    )
                    .child(when(
                        move || peers.with(Vec::is_empty),
                        move || {
                            text("添加另一台 Windows 设备后可以排列屏幕。").text_color(p.text_2)
                        },
                    ))
                    .child(view().flex_row().flex_wrap().gap_2().child(each(
                        peers,
                        String::clone,
                        move |id, _| {
                            let id = id.get_untracked();
                            let name_id = id.clone();
                            let selected_id = id.clone();
                            let selected = computed(move || {
                                active.with(|peer| peer.as_ref() == Some(&selected_id))
                            });
                            live_button(
                                move || {
                                    let name =
                                        ui.state.with(|state| peer_label(&state.devices, &name_id));
                                    if selected.get() {
                                        format!("已选 {name}")
                                    } else {
                                        name
                                    }
                                    .into()
                                },
                                move || {
                                    self.selected.set(Some(id.clone()));
                                    self.offset.set(String::new());
                                    ui.send(node::Action::DesktopInput(Action::Refresh(
                                        id.clone(),
                                    )));
                                },
                                p,
                            )
                            .h(px(27.0))
                            .px(px(9.0))
                            .rounded_full()
                            .text_size(px(12.0))
                            .border_color(p.border)
                            .text_color(p.text_2)
                            .selected(move || selected.get())
                            .selected_style(move |style| {
                                style
                                    .bg(p.accent_soft)
                                    .border_color(p.accent)
                                    .text_color(p.accent)
                                    .font_weight(FontWeight::SEMIBOLD)
                            })
                        },
                    )))
                    .child(when(
                        move || !editing.get(),
                        move || dynamic(move || diagram.get().render(p)),
                    ))
                    .child(when(
                        move || can_edit.get() && !editing.get(),
                        move || {
                            action_button_sm(
                                "编辑屏幕摆放",
                                ButtonVariant::Secondary,
                                p,
                                move || self.draft.set(Some(initial_layout())),
                            )
                            .self_start()
                        },
                    ))
                    .child(dynamic(move || {
                        let draft = self.draft.get()?;
                        Some(self.layout_editor(ui, draft, local.get().as_deref()))
                    }))
                    .child(when(
                        move || !editing.get() && active.with(Option::is_some),
                        move || {
                            let mut directions = view().flex_row().flex_wrap().gap_2();
                            for (label, edge) in [
                                ("左侧", Edge::Left),
                                ("右侧", Edge::Right),
                                ("上方", Edge::Top),
                                ("下方", Edge::Bottom),
                            ] {
                                let selected =
                                    computed(move || diagram.with(|preview| preview.on_edge(edge)));
                                directions = directions.child(
                                    chip_toggle_button(label, false, false, p, move || {
                                        let Some(peer) = active.get_untracked() else {
                                            return;
                                        };
                                        let offset = self.offset.get_untracked();
                                        let offset = if offset.trim().is_empty() {
                                            Ok(0)
                                        } else {
                                            offset.trim().parse()
                                        };
                                        match offset {
                                            Ok(offset) => ui.send(node::Action::DesktopInput(
                                                Action::Arrange { peer, edge, offset },
                                            )),
                                            Err(_) => ui.message.set("偏移量须为整数像素。".into()),
                                        }
                                    })
                                    .selected(move || selected.get())
                                    .selected_style(
                                        move |style| {
                                            style
                                                .bg(p.accent_soft)
                                                .border_color(p.accent)
                                                .text_color(p.accent)
                                                .font_weight(FontWeight::SEMIBOLD)
                                        },
                                    ),
                                );
                            }
                            row_item(p, true)
                                .px(px(0.0))
                                .justify_start()
                                .child(text("将所选设备放在此设备的哪一侧？"))
                                .child(
                                    input()
                                        .value(move || self.offset.get())
                                        .placeholder("沿相邻边偏移像素，默认 0")
                                        .on_change(move |value: &str| {
                                            self.offset.set(value.to_owned())
                                        })
                                        .h(px(29.0))
                                        .px(px(8.0))
                                        .rounded(px(7.0))
                                        .border_1()
                                        .border_color(p.border_strong)
                                        .bg(p.bg_card)
                                        .text_color(p.text_1),
                                )
                                .child(directions)
                        },
                    ))
                    .child(when(
                        move || !editing.get() && active.with(Option::is_some),
                        move || {
                            live_button(
                                move || {
                                    let peer = active.get().unwrap_or_default();
                                    let name =
                                        ui.state.with(|state| peer_label(&state.devices, &peer));
                                    if allowed.get() {
                                        format!("禁止 {name} 控制此设备")
                                    } else {
                                        format!("允许 {name} 控制此设备")
                                    }
                                    .into()
                                },
                                move || {
                                    if let Some(peer) = active.get_untracked() {
                                        ui.send(node::Action::DesktopInput(Action::Permit {
                                            peer,
                                            allowed: !allowed.get_untracked(),
                                        }));
                                    }
                                },
                                p,
                            )
                            .self_start()
                        },
                    )),
            )
            .into_element()
    }

    fn layout_editor(self, ui: Ui, draft: LayoutDraft, local: Option<&str>) -> AnyElement {
        let p = UiPalette::light();
        let mut panel = view()
            .gap_2()
            .child(text("拖动屏幕调整摆放，靠近相邻屏边时自动吸附。").text_color(p.text_2));
        let tiles: Vec<_> = draft.placements.iter().filter_map(placement_rect).collect();
        let Some(bounds) = Rect::bounds(&tiles) else {
            return panel.into_element();
        };
        let width = self.canvas_width.get().max(80.0);
        let height = 260.0;
        let scale = ((width - 24.0) / (bounds.right - bounds.left) as f32)
            .min((height - 24.0) / (bounds.bottom - bounds.top) as f32)
            .min(0.22);
        let left = (width - (bounds.right - bounds.left) as f32 * scale) * 0.5;
        let top = (height - (bounds.bottom - bounds.top) as f32 * scale) * 0.5;
        let mut canvas = desk_stage(p).relative().w_full().h(px(height)).on_layout(
            move |bounds: &Bounds<Points>| {
                if bounds.size.width.0 >= 80.0
                    && self.canvas_width.get_untracked() != bounds.size.width.0
                {
                    self.canvas_width.set(bounds.size.width.0);
                }
            },
        );
        for (index, placement) in draft.placements.iter().enumerate() {
            let Some(tile) = placement_rect(placement) else {
                continue;
            };
            let Some(desktop) = Rect::bounds(&placement.monitors) else {
                continue;
            };
            let id = placement.node.to_string();
            let is_local = local == Some(id.as_str());
            let peer = placement.node;
            let node = *placement.node.as_bytes();
            let colors = computed(move || {
                let paused = ui
                    .state
                    .with(|s| s.desktop_input.input.suspended_for_stream.contains(&peer));
                tile_colors(is_local, paused, p)
            });
            let x = left + (tile.left - bounds.left) as f32 * scale;
            let y = top + (tile.top - bounds.top) as f32 * scale;
            let tile_width = (tile.right - tile.left) as f32 * scale;
            let tile_height = (tile.bottom - tile.top) as f32 * scale;
            let mut tile = view()
                .absolute()
                .w(px(tile_width))
                .h(px(tile_height))
                .left(move || {
                    px(x + self
                        .drag
                        .get()
                        .filter(|drag| drag.index == index && drag.node == node)
                        .map_or(0.0, |drag| drag.delta[0]))
                })
                .top(move || {
                    px(y + self
                        .drag
                        .get()
                        .filter(|drag| drag.index == index && drag.node == node)
                        .map_or(0.0, |drag| drag.delta[1]))
                })
                .items_center()
                .justify_center()
                .claim_touches(TouchClaim::on_move().ask(|request: &ClaimRequest| {
                    if request
                        .event
                        .gesture
                        .delta
                        .x
                        .0
                        .hypot(request.event.gesture.delta.y.0)
                        >= 2.0
                    {
                        request.claim();
                    }
                }))
                .keep_touches(true)
                .on_responder_grant(move |event: &ResponderEvent| {
                    self.drag.set(Some(LayoutDrag {
                        index,
                        node,
                        start: [event.page.x.0, event.page.y.0],
                        delta: [0.0; 2],
                    }));
                })
                .on_responder_move(move |event: &ResponderEvent| {
                    self.drag.update(|drag| {
                        if let Some(drag) = drag
                            .as_mut()
                            .filter(|drag| drag.index == index && drag.node == node)
                        {
                            drag.delta = [
                                event.page.x.0 - drag.start[0],
                                event.page.y.0 - drag.start[1],
                            ];
                        }
                    });
                })
                .on_responder_release(move |event: &ResponderEvent| {
                    let Some(drag) = self
                        .drag
                        .get_untracked()
                        .filter(|drag| drag.index == index && drag.node == node)
                    else {
                        return;
                    };
                    let dx = ((event.page.x.0 - drag.start[0]) / scale).round() as i32;
                    let dy = ((event.page.y.0 - drag.start[1]) / scale).round() as i32;
                    // Rebuilding the canvas can replace this listener's region.
                    // Commit the drop on the UI executor after touch dispatch.
                    spawn(async move {
                        if self.drag.get_untracked() != Some(drag) {
                            return;
                        }
                        self.drag.set(None);
                        self.draft.update(|draft| {
                            let Some(draft) = draft else { return };
                            let Some(placement) = draft
                                .placements
                                .get_mut(drag.index)
                                .filter(|p| p.node.as_bytes() == &drag.node)
                            else {
                                return;
                            };
                            let point = &mut placement.offset;
                            point.x = point.x.saturating_add(dx).clamp(-1_000_000, 1_000_000);
                            point.y = point.y.saturating_add(dy).clamp(-1_000_000, 1_000_000);
                            snap(&mut draft.placements, drag.index, (10.0 / scale) as i32);
                        });
                    });
                })
                .on_responder_terminate(move |_: &ResponderEvent| {
                    if self
                        .drag
                        .get_untracked()
                        .is_some_and(|drag| drag.index == index && drag.node == node)
                    {
                        self.drag.set(None);
                    }
                });
            for screen in &placement.monitors {
                tile = tile.child(
                    view()
                        .absolute()
                        .left(px((screen.left - desktop.left) as f32 * scale))
                        .top(px((screen.top - desktop.top) as f32 * scale))
                        .w(px((screen.right - screen.left) as f32 * scale))
                        .h(px((screen.bottom - screen.top) as f32 * scale))
                        .rounded(px(TILE_RADIUS))
                        .bg(move || colors.get().0)
                        .border_1()
                        .border_color(move || colors.get().1)
                        .pointer_events(PointerEvents::None),
                );
            }
            canvas = canvas.child(
                tile.gap_1()
                    .child((tile_height >= 56.0 && tile_width >= 64.0).then(|| {
                        icon_view(
                            UiIcon::Monitor,
                            20.0,
                            if is_local { p.accent } else { p.text_2 },
                        )
                        .pointer_events(PointerEvents::None)
                    }))
                    .child(
                        text(move || ui.state.with(|s| peer_label(&s.devices, &id)))
                            .max_w(px((tile_width - 8.0).max(0.0)))
                            .truncate()
                            .text_center()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text_1),
                    ),
            );
        }
        for (index, placement) in draft.placements.iter().enumerate() {
            for other in &draft.placements[index + 1..] {
                let from = placement.node;
                let to = other.node;
                for seam in placement.shared_edges(other) {
                    let width = ((seam.right - seam.left) as f32 * scale).max(3.0);
                    let height = ((seam.bottom - seam.top) as f32 * scale).max(3.0);
                    canvas = canvas.child(
                        view()
                            .absolute()
                            .left(px(left + (seam.left - bounds.left) as f32 * scale - 1.0))
                            .top(px(top + (seam.top - bounds.top) as f32 * scale - 1.0))
                            .w(px(width))
                            .h(px(height))
                            .bg(move || {
                                ui.state.with(|s| {
                                    let input = &s.desktop_input.input;
                                    if input.suspended_for_stream.contains(&from)
                                        || input.suspended_for_stream.contains(&to)
                                    {
                                        p.amber
                                    } else if input.enabled {
                                        p.accent
                                    } else {
                                        p.dot_offline
                                    }
                                })
                            })
                            .opacity(move || {
                                if self.drag.get().is_some() {
                                    0.0_f32
                                } else {
                                    1.0_f32
                                }
                            })
                            .pointer_events(PointerEvents::None),
                    );
                }
            }
        }
        panel = panel.child(canvas);
        let placed = draft
            .placements
            .iter()
            .map(|p| p.node.to_string())
            .collect::<Vec<_>>();
        let addable = computed(move || {
            ui.state.with(|state| {
                state
                    .devices
                    .iter()
                    .filter(|device| !device.own && !placed.contains(&device.id))
                    .map(|device| device.id.clone())
                    .collect::<Vec<_>>()
            })
        });
        panel = panel.child(each(addable, String::clone, move |id, _| {
            let id = id.get_untracked();
            let Ok(key) = id.parse() else {
                return view().into_element();
            };
            let monitors = computed(move || {
                ui.state
                    .with(|s| s.desktop_input.input.display_sizes.get(&key).cloned())
            });
            let label_id = id.clone();
            live_button(
                move || {
                    let name = ui.state.with(|s| peer_label(&s.devices, &label_id));
                    if monitors.with(Option::is_some) {
                        format!("加入布局 · {name}")
                    } else {
                        format!("读取屏幕尺寸 · {name}")
                    }
                    .into()
                },
                move || {
                    if let Some(monitors) = monitors.get_untracked()
                        && let Some(screen) = Rect::bounds(&monitors)
                    {
                        self.draft.update(|draft| {
                            if let Some(draft) = draft {
                                draft.placements.push(Placement {
                                    node: key,
                                    monitors,
                                    offset: Point::new(
                                        bounds.right - screen.left,
                                        bounds.top - screen.top,
                                    ),
                                });
                            }
                        });
                    } else {
                        ui.send(node::Action::DesktopInput(Action::Refresh(id.clone())));
                    }
                },
                p,
            )
            .self_start()
            .into_element()
        }));
        panel
            .child(
                view()
                    .flex_row()
                    .flex_wrap()
                    .gap_2()
                    .child(action_button_sm(
                        "保存布局",
                        ButtonVariant::Primary,
                        p,
                        move || {
                            if draft.placements.len() < 2 {
                                ui.message.set("请先加入另一台设备。".into());
                                return;
                            }
                            if Arrangement::new(draft.placements.clone()).is_err() {
                                ui.message
                                    .set("屏幕摆放有重叠或超出范围，请调整后保存。".into());
                                return;
                            }
                            let (done, saved) = oneshot::channel();
                            ui.send(node::Action::DesktopInput(Action::Save {
                                edit_session_id: draft.edit_session_id,
                                placements: draft.placements.clone(),
                                version: draft.version,
                                done,
                            }));
                            let submitted = draft.clone();
                            spawn(async move {
                                if let Ok(Ok(new_ver)) = saved.await {
                                    self.draft.update(|current| {
                                        reconcile_saved_draft(current, &submitted, new_ver);
                                    });
                                }
                            });
                        },
                    ))
                    .child(action_button_sm(
                        "取消编辑",
                        ButtonVariant::Secondary,
                        p,
                        move || {
                            self.drag.set(None);
                            self.draft.set(None);
                        },
                    )),
            )
            .into_element()
    }
}

#[derive(Clone, PartialEq)]
struct LayoutPreview {
    peer_name: Option<String>,
    layout: Option<(Placement, Placement)>,
    local: Option<Vec<Rect>>,
    remote: Option<Vec<Rect>>,
    paused: bool,
}

impl LayoutPreview {
    fn on_edge(&self, edge: Edge) -> bool {
        let Some((local, peer)) = &self.layout else {
            return false;
        };
        local.physical_monitors().any(|a| {
            peer.physical_monitors().any(|b| {
                let (start, end) = edge.span(a);
                let (peer_start, peer_end) = edge.span(b);
                edge.line(a) == edge.opposite().line(b) && start.max(peer_start) < end.min(peer_end)
            })
        })
    }

    fn render(self, p: UiPalette) -> Option<View> {
        let stage = desk_stage(p).p_3().gap_2();
        if let (Some((a, b)), Some(name)) = (self.layout, self.peer_name.as_ref()) {
            let (x, y) = (Rect::bounds(&a.monitors)?, Rect::bounds(&b.monitors)?);
            let left = y.right + b.offset.x == x.left + a.offset.x;
            let right = x.right + a.offset.x == y.left + b.offset.x;
            let top = y.bottom + b.offset.y == x.top + a.offset.y;
            let saved_offset = if left || right {
                y.top + b.offset.y - x.top - a.offset.y
            } else {
                y.left + b.offset.x - x.left - a.offset.x
            };
            let local = self.local.as_deref().unwrap_or(&a.monitors);
            let remote = self.remote.as_deref().unwrap_or(&b.monitors);
            let here = display(
                "此设备",
                Rect::bounds(local).unwrap_or(x),
                local.len(),
                true,
                false,
                p,
            );
            let there = display(
                name,
                Rect::bounds(remote).unwrap_or(y),
                remote.len(),
                false,
                self.paused,
                p,
            );
            let row = view().gap_2().when(left || right, |row| row.flex_row());
            let row = if left || top {
                row.child(there).child(here)
            } else {
                row.child(here).child(there)
            };
            return Some(stage.child(row).child(
                text(format!("已保存的边缘偏移：{saved_offset} 像素")).text_color(p.text_2),
            ));
        }

        let here = self.local.as_ref().and_then(|monitors| {
            Some(display(
                "此设备",
                Rect::bounds(monitors)?,
                monitors.len(),
                true,
                false,
                p,
            ))
        });
        let there = self
            .peer_name
            .zip(self.remote)
            .and_then(|(name, monitors)| {
                Some(display(
                    name,
                    Rect::bounds(&monitors)?,
                    monitors.len(),
                    false,
                    self.paused,
                    p,
                ))
            });
        let caption = if there.is_some() {
            "尚未保存所选设备的屏幕摆放"
        } else if here.is_some() {
            "本机屏幕"
        } else {
            "尚未读取屏幕尺寸"
        };
        Some(
            stage
                .child(text(caption).text_color(p.text_2))
                .child(view().flex_row().gap_2().child(here).child(there)),
        )
    }
}

fn live_button(
    label: impl Fn() -> SharedString + 'static,
    action: impl Fn() + 'static,
    p: UiPalette,
) -> ButtonElement {
    // Keep the press target mounted when state or a peer's display name changes.
    let label = computed(label);
    button()
        .accessibility_label(move || Some(label.get()))
        .on_press(action)
        .h(px(29.0))
        .px(px(11.0))
        .justify_center()
        .rounded(px(7.0))
        .border_1()
        .border_color(p.border_strong)
        .bg(p.bg_card)
        .text_size(px(12.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(p.text_1)
        .hover(|style| style.opacity(0.9))
        .active(|style| style.opacity(0.85))
        .focus_visible(|style| style.outline(px(2.0)).outline_color(p.accent))
        .child(text(move || label.get()))
}

fn service_card(ui: Ui, p: UiPalette) -> View {
    let enabled = computed(move || ui.state.with(|s| s.desktop_input.input.enabled));
    let tone = computed(move || {
        ui.state.with(|state| {
            let input = &state.desktop_input.input;
            if input.controlling.is_some() || input.controlled_by.is_some() {
                Tone::Blue
            } else if !input.capable || !input.enabled {
                Tone::Neutral
            } else if !input.available || !input.suspended_for_stream.is_empty() {
                Tone::Amber
            } else if !input.standby.is_empty() {
                Tone::Green
            } else {
                Tone::Neutral
            }
        })
    });
    let suspended = computed(move || {
        ui.state
            .with(|s| s.desktop_input.stream_suspension_text(&s.devices))
    });
    let error = computed(move || {
        ui.state.with(|s| {
            s.desktop_input.error.clone().or_else(|| {
                s.desktop_input.input.handoff_issue.map(|(peer, issue)| {
                    format!(
                        "{} · {}",
                        peer_label(&s.devices, &peer.to_string()),
                        issue_text(issue)
                    )
                })
            })
        })
    });

    card(p)
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(10.0))
                        .child(icon_view(UiIcon::CrossScreen, 22.0, p.accent))
                        .child(
                            view()
                                .gap_1()
                                .child(
                                    text("跨屏键鼠")
                                        .text_size(px(14.5))
                                        .font_weight(FontWeight::SEMIBOLD),
                                )
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap_2()
                                        .child(dynamic(move || status_dot(Some(tone.get()), p)))
                                        .child(
                                            text(move || {
                                                ui.state.with(|s| {
                                                    s.desktop_input.control_text(&s.devices)
                                                })
                                            })
                                            .text_color(p.text_2),
                                        ),
                                ),
                        ),
                )
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .gap_2()
                        .child(
                            live_button(
                                move || {
                                    if enabled.get() {
                                        "关闭键鼠共享"
                                    } else {
                                        "开启键鼠共享"
                                    }
                                    .into()
                                },
                                move || {
                                    ui.send(node::Action::DesktopInput(Action::Enable(
                                        !enabled.get_untracked(),
                                    )));
                                },
                                p,
                            )
                            .bg(move || if enabled.get() { p.bg_card } else { p.accent })
                            .border_color(move || {
                                if enabled.get() {
                                    p.border_strong
                                } else {
                                    p.accent
                                }
                            })
                            .text_color(move || if enabled.get() { p.text_1 } else { p.on_accent }),
                        )
                        .child(action_button_sm(
                            "一键强制释放／归还键鼠",
                            ButtonVariant::Danger,
                            p,
                            move || {
                                #[cfg(all(windows, feature = "host-runtime"))]
                                if let Some(next) = ui.worker.force_release_desktop_input() {
                                    ui.state.update(|snapshot| snapshot.desktop_input = next);
                                    return;
                                }
                                ui.send(node::Action::DesktopInput(Action::ForceRelease));
                            },
                        )),
                ),
        )
        .child(dynamic(move || {
            suspended
                .get()
                .map(|message| inline_note(message, Tone::Amber, p))
        }))
        .child(dynamic(move || {
            error
                .get()
                .map(|message| inline_note(message, Tone::Red, p))
        }))
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .gap(px(12.0))
                .text_color(p.text_2)
                .text_size(px(12.5))
                .child(text("左 Ctrl＋左 Alt＋Esc 收回键鼠"))
                .child(dynamic(move || {
                    ui.state.with(|s| {
                        let reason = s.desktop_input.input.last_reason;
                        (ui.developer_debug.get() || reason.is_some()).then(|| {
                            text(format!("最近中断原因：{}", reason.map_or("无", end_text)))
                        })
                    })
                }))
                .child(dynamic(move || {
                    ui.state.with(|s| {
                        let input = &s.desktop_input;
                        (ui.developer_debug.get()
                            || input.input.drag != DesktopDragStatus::Idle
                            || input.input.drop_error.is_some())
                        .then(|| text(format!("拖放：{}", input.drag_text())))
                    })
                })),
        )
}

fn desk_stage(p: UiPalette) -> View {
    view()
        .rounded(px(RADIUS_LG))
        .bg(DESK_STAGE)
        .border_1()
        .border_color(p.border)
}

fn tile_colors(local: bool, paused: bool, p: UiPalette) -> (Color, Color) {
    if local {
        (LOCAL_TILE, p.accent_border_strong)
    } else if paused {
        (PAUSED_TILE, p.amber_border)
    } else {
        (p.bg_card, p.border_strong)
    }
}

fn placement_rect(placement: &Placement) -> Option<Rect> {
    let bounds = Rect::bounds(&placement.monitors)?;
    Some(Rect::new(
        bounds.left + placement.offset.x,
        bounds.top + placement.offset.y,
        bounds.right + placement.offset.x,
        bounds.bottom + placement.offset.y,
    ))
}

fn snap(placements: &mut [Placement], index: usize, tolerance: i32) {
    let mut best = None;
    for moved in placements[index].physical_monitors() {
        let targets = placements
            .iter()
            .enumerate()
            .filter(|(other, _)| *other != index)
            .flat_map(|(_, placement)| placement.physical_monitors());
        for target in targets {
            let horizontal = moved.top < target.bottom && target.top < moved.bottom;
            let vertical = moved.left < target.right && target.left < moved.right;
            for (allowed, x, y) in [
                (horizontal, target.right - moved.left, 0),
                (horizontal, target.left - moved.right, 0),
                (vertical, 0, target.bottom - moved.top),
                (vertical, 0, target.top - moved.bottom),
            ] {
                let distance = x.abs() + y.abs();
                if allowed
                    && distance <= tolerance
                    && best.is_none_or(|(previous, _, _)| distance < previous)
                {
                    best = Some((distance, x, y));
                }
            }
        }
    }
    if let Some((_, x, y)) = best {
        placements[index].offset.x += x;
        placements[index].offset.y += y;
    }
}

#[cfg(feature = "host-runtime")]
pub(crate) fn settings_error(error: &ClientError) -> &'static str {
    if let Some(issue) = error.downcast_ref::<DesktopInputIssue>() {
        return issue_text(*issue);
    }
    const MESSAGES: [&str; 4] = [
        "屏幕布局重叠或设备数量无效。",
        "屏幕布局需要包含本机和当前网络的设备。",
        "保存多设备布局前，请让布局内的设备上线并升级 MioCube。",
        "屏幕布局已在另一台设备上更改，请重新打开布局后再保存。",
    ];
    let message = error.to_string();
    MESSAGES
        .into_iter()
        .find(|&allowed| allowed == message)
        .unwrap_or("键鼠设置未更新。")
}

pub(crate) fn issue_text(issue: DesktopInputIssue) -> &'static str {
    use DesktopInputIssue::*;
    match issue {
        Unavailable => "对端桌面暂不可用",
        PermissionDenied => "未获准控制该设备",
        Busy => "该设备正在共享键鼠",
        LayoutChanged => "两端屏幕布局尚未同步",
        NoSharedEdge => "这里没有可越界的公共边",
        AmbiguousEdge => "这段屏边同时连接多台设备，请调整布局",
        DisplayChanged => "接管期间屏幕尺寸发生变化",
        Transport => "连接中断或接管未完成",
        InputQueueFull => "输入积压，键鼠已收回",
    }
}

fn end_text(reason: DesktopInputEndReason) -> &'static str {
    use DesktopInputEndReason::*;
    match reason {
        ForceReleased => "已强制归还",
        Escape => "已按 Esc 取消",
        LocalInput => "本机操作已收回键鼠",
        SessionLocked => "桌面已锁定或注销",
        Suspended => "设备进入睡眠",
        DesktopStream => "已让出键鼠给桌面串流",
        DisplayChanged => "屏幕配置已更改",
        MotionBlocked => "鼠标输入持续受阻，已自动归还键鼠（受控端可能打开了管理员窗口）",
        AckTimeout => "输入确认超时",
        Disconnected => "输入连接中断",
        PeerReleased => "对端已归还键鼠",
        PeerRevoked => "权限已撤销",
        Disabled => "键鼠共享已关闭",
        LayoutChanged => "屏幕布局已更改",
        InputQueueFull => "输入积压，键鼠已收回",
        Returned => "键鼠已返回源端",
        Closed => "键鼠服务已关闭",
    }
}

fn display(
    name: impl Into<String>,
    bounds: Rect,
    monitors: usize,
    local: bool,
    paused: bool,
    p: UiPalette,
) -> View {
    let (fill, stroke) = tile_colors(local, paused, p);
    view()
        .flex_1()
        .min_w(px(0.0))
        .p(px(10.0))
        .gap_1()
        .rounded(px(TILE_RADIUS))
        .bg(fill)
        .border_1()
        .border_color(stroke)
        .child(icon_view(
            UiIcon::Monitor,
            24.0,
            if local { p.accent } else { p.text_2 },
        ))
        .child(text(name.into()).font_weight(FontWeight::SEMIBOLD))
        .child(
            text(format!(
                "{} × {} 像素 · {} 台显示器",
                bounds.right - bounds.left,
                bounds.bottom - bounds.top,
                monitors
            ))
            .text_size(px(12.5))
            .text_color(p.text_2),
        )
}

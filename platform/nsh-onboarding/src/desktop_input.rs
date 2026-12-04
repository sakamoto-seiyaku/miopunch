use miopunch_native_probe::{
    desktop_input::{
        DesktopInputIssue, DesktopInputStatus, DesktopLayoutVersion, Edge, Placement, Point, Rect,
    },
    native_client::{ClientError, NativeClient},
};
use nsh_base::{input, theme};
use nsh_core::{
    PointerEvents,
    element::{AnyElement, ClaimRequest, ResponderEvent, TouchClaim},
    prelude::*,
};
use tokio::sync::oneshot;

use crate::{
    Ui, control,
    diagnostics::{
        self, DiagnosticError, ServiceDiagnostic, ServiceSlot, sanitize_diagnostic_text,
    },
    node, peer_label,
};

pub(crate) enum Action {
    Enable(bool),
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
        placements: Vec<Placement>,
        version: Option<DesktopLayoutVersion>,
        done: oneshot::Sender<Result<(), String>>,
    },
}

impl Action {
    pub(crate) async fn run(self, client: &NativeClient) -> Result<(), ClientError> {
        match self {
            Self::Enable(enabled) => client.set_desktop_input_enabled(enabled).await,
            Self::Arrange { peer, edge, offset } => {
                client
                    .arrange_desktop_input(peer.parse()?, edge, offset)
                    .await
            }
            Self::Permit { peer, allowed } => {
                client
                    .set_desktop_input_permission(peer.parse()?, allowed)
                    .await
            }
            Self::Refresh(peer) => {
                let _ = client.refresh_desktop_input_display(peer.parse()?).await;
                Ok(())
            }
            Self::Save {
                placements,
                version,
                done,
            } => {
                let result = client.save_desktop_input_layout(placements, version).await;
                let _ = done.send(result.as_ref().map(|_| ()).map_err(ToString::to_string));
                result
            }
        }
    }
}

#[derive(Clone, Default, PartialEq)]
pub(crate) struct ViewState {
    input: DesktopInputStatus,
    error: Option<String>,
    latest_error: Option<DiagnosticError>,
}

impl ViewState {
    pub(crate) fn read(client: &NativeClient, ready: bool, error: Option<String>) -> Self {
        if !ready {
            return Self::default();
        }
        Self {
            input: client.desktop_input_status(),
            error: error.map(|reason| sanitize_diagnostic_text(&reason)),
            latest_error: None,
        }
    }

    pub(crate) fn sync_error_from(&mut self, previous: &Self, devices: &[node::Device]) {
        let current = self
            .error
            .clone()
            .or_else(|| self.input.drop_error.clone())
            .or_else(|| {
                self.input.handoff_issue.map(|(peer, issue)| {
                    format!(
                        "{} · {}",
                        peer_label(devices, &peer.to_string()),
                        issue_text(issue)
                    )
                })
            });
        self.latest_error = diagnostics::sync_error(previous.latest_error.as_ref(), current);
    }

    pub(crate) fn diagnostic(&self, devices: &[node::Device]) -> ServiceDiagnostic {
        let status = if let Some(target) = self.input.controlling {
            format!("控制 {}", peer_label(devices, &target.to_string()))
        } else if let Some(controller) = self.input.controlled_by {
            format!("受控于 {}", peer_label(devices, &controller.to_string()))
        } else if !self.input.capable {
            "不可用".into()
        } else if !self.input.available {
            "桌面未解锁".into()
        } else if self.input.enabled {
            format!("开(允许 {})", self.input.permitted_members.len())
        } else {
            "关".into()
        };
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
    drag: Signal<Option<LayoutDrag>>,
    canvas_width: Signal<f32>,
}

#[derive(Clone, PartialEq)]
struct LayoutDraft {
    version: Option<DesktopLayoutVersion>,
    placements: Vec<Placement>,
}

#[derive(Clone, Copy, PartialEq)]
struct LayoutDrag {
    index: usize,
    start: [f32; 2],
    delta: [f32; 2],
}

impl Panel {
    pub(crate) fn new() -> Self {
        Self {
            selected: signal(None),
            offset: signal(String::new()),
            draft: signal(None),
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

    pub(crate) fn render(self, ui: Ui, state: &ViewState, devices: &[node::Device]) -> AnyElement {
        let status = &state.input;
        let label = |id: &str| peer_label(devices, id);
        let mut pane = view().gap_3();
        if let Some(error) = &state.error {
            return pane.child(text(error.clone())).into_element();
        }
        if !status.available {
            return pane
                .child(text("解锁 Windows 桌面后即可共享键鼠。"))
                .into_element();
        }
        if let Some(error) = &status.drop_error {
            pane = pane.child(text(format!(
                "文件投放失败：{}",
                sanitize_diagnostic_text(error)
            )));
        }
        if let Some((peer, issue)) = status.handoff_issue {
            pane = pane.child(text(format!(
                "{} · {}",
                label(&peer.to_string()),
                issue_text(issue)
            )));
        }
        let enabled = status.enabled;
        pane = pane.child(control(
            if enabled {
                "关闭键鼠共享"
            } else {
                "开启键鼠共享"
            },
            move || {
                ui.send(node::Action::DesktopInput(Action::Enable(!enabled)));
            },
        ));
        if let Some(peer) = status.controlling {
            pane = pane
                .child(text(format!("正在控制 {}", label(&peer.to_string()))))
                .child(text("左 Ctrl＋左 Alt＋Esc 收回键鼠"));
        }
        if let Some(peer) = status.controlled_by {
            pane = pane.child(text(format!("正由 {} 控制", label(&peer.to_string()))));
        }

        let Some(local) = devices.iter().find(|device| device.own) else {
            return pane.into_element();
        };
        let selected = self.selected.get();
        let saved_peer = status.arrangement.as_ref().and_then(|layout| {
            layout
                .placements()
                .iter()
                .find(|placement| placement.node.to_string() != local.id)
                .map(|placement| placement.node.to_string())
        });
        let peers: Vec<_> = devices.iter().filter(|device| !device.own).collect();
        let active = selected
            .as_ref()
            .and_then(|id| peers.iter().find(|peer| peer.id == *id).copied())
            .or_else(|| {
                saved_peer
                    .as_ref()
                    .and_then(|id| peers.iter().find(|peer| peer.id == *id).copied())
            })
            .or_else(|| peers.first().copied());
        let Some(peer) = active else {
            return pane
                .child(text("添加另一台 Windows 设备后可以排列屏幕。"))
                .into_element();
        };

        let mut choices = view().gap_2();
        for device in peers {
            let id = device.id.clone();
            let name = label(&id);
            let label = if id == peer.id {
                format!("已选 {name}")
            } else {
                name
            };
            choices = choices.child(control(label, move || {
                self.selected.set(Some(id.clone()));
                self.offset.set(String::new());
                ui.send(node::Action::DesktopInput(Action::Refresh(id.clone())));
            }));
        }
        pane = pane.child(choices);

        if let Some(layout) = &status.arrangement
            && let (Ok(local_id), Ok(peer_id)) = (local.id.parse(), peer.id.parse())
            && let (Some(local), Some(remote)) = (layout.desktop(local_id), layout.desktop(peer_id))
            && let (Some(a), Some(b)) = (
                Rect::bounds(&local.monitors),
                Rect::bounds(&remote.monitors),
            )
        {
            let ax = a.left + local.offset.x;
            let ay = a.top + local.offset.y;
            let bx = b.left + remote.offset.x;
            let by = b.top + remote.offset.y;
            let left = b.right + remote.offset.x == ax;
            let right = a.right + local.offset.x == bx;
            let top = b.bottom + remote.offset.y == ay;
            let mut diagram = view().gap_2();
            if left || right {
                diagram = diagram.flex_row();
            }
            let local_size = status
                .display_sizes
                .get(&local.node)
                .unwrap_or(&local.monitors);
            let remote_size = status
                .display_sizes
                .get(&remote.node)
                .unwrap_or(&remote.monitors);
            let local_card = display(
                "此设备",
                Rect::bounds(local_size).unwrap_or(a),
                local_size.len(),
            );
            let remote_card = display(
                label(&peer.id),
                Rect::bounds(remote_size).unwrap_or(b),
                remote_size.len(),
            );
            diagram = if left || top {
                diagram.child(remote_card).child(local_card)
            } else {
                diagram.child(local_card).child(remote_card)
            };
            let saved_offset = if left || right { by - ay } else { bx - ax };
            pane = pane
                .child(diagram)
                .child(text(format!("已保存的边缘偏移：{saved_offset} 像素")));
        } else if let Ok(key) = peer.id.parse()
            && let Some(monitors) = status.display_sizes.get(&key)
            && let Some(bounds) = Rect::bounds(monitors)
        {
            pane = pane.child(display(label(&peer.id), bounds, monitors.len()));
        }

        if let Some(draft) = self.draft.get() {
            return pane
                .child(self.layout_editor(ui, status, devices, draft))
                .into_element();
        }
        let initial = status.arrangement.as_ref().map_or_else(
            || {
                local
                    .id
                    .parse()
                    .ok()
                    .and_then(|key| {
                        let monitors = status.display_sizes.get(&key)?.clone();
                        (!monitors.is_empty()).then_some(vec![Placement {
                            node: key,
                            offset: Point::default(),
                            monitors,
                        }])
                    })
                    .unwrap_or_default()
            },
            |layout| layout.placements().to_vec(),
        );
        let version = status.layout_version;
        if !initial.is_empty() {
            pane = pane.child(control("编辑屏幕摆放", move || {
                self.draft.set(Some(LayoutDraft {
                    version,
                    placements: initial.clone(),
                }));
            }));
        }
        pane = pane.child(text("将所选设备放在此设备的哪一侧？")).child(
            input()
                .value(move || self.offset.get())
                .placeholder("沿相邻边偏移像素，默认 0")
                .on_change(move |value: &str| self.offset.set(value.to_owned())),
        );
        let mut directions = view().flex_row().gap_2();
        for (label, edge) in [
            ("左侧", Edge::Left),
            ("右侧", Edge::Right),
            ("上方", Edge::Top),
            ("下方", Edge::Bottom),
        ] {
            let id = peer.id.clone();
            directions = directions.child(control(label, move || {
                let offset = self.offset.get();
                let offset = if offset.trim().is_empty() {
                    Ok(0)
                } else {
                    offset.trim().parse()
                };
                match offset {
                    Ok(offset) => ui.send(node::Action::DesktopInput(Action::Arrange {
                        peer: id.clone(),
                        edge,
                        offset,
                    })),
                    Err(_) => ui.message.set("偏移量须为整数像素。".into()),
                }
            }));
        }
        let allowed = peer
            .id
            .parse()
            .ok()
            .is_some_and(|id| status.permitted_members.contains(&id));
        let peer_id = peer.id.clone();
        let name = label(&peer.id);
        pane.child(directions)
            .child(control(
                if allowed {
                    format!("禁止 {name} 控制此设备")
                } else {
                    format!("允许 {name} 控制此设备")
                },
                move || {
                    ui.send(node::Action::DesktopInput(Action::Permit {
                        peer: peer_id.clone(),
                        allowed: !allowed,
                    }));
                },
            ))
            .into_element()
    }

    fn layout_editor(
        self,
        ui: Ui,
        status: &DesktopInputStatus,
        devices: &[node::Device],
        draft: LayoutDraft,
    ) -> AnyElement {
        let mut panel = view().gap_2();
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
        let mut canvas = view()
            .relative()
            .w_full()
            .h(px(height))
            .rounded(px(8.0))
            .bg(move || theme().muted)
            .on_layout(move |bounds: &Bounds<Points>| {
                if bounds.size.width.0 >= 80.0
                    && self.canvas_width.get_untracked() != bounds.size.width.0
                {
                    self.canvas_width.set(bounds.size.width.0);
                }
            });
        for (index, placement) in draft.placements.iter().enumerate() {
            let Some(tile) = placement_rect(placement) else {
                continue;
            };
            let Some(desktop) = Rect::bounds(&placement.monitors) else {
                continue;
            };
            let name = peer_label(devices, &placement.node.to_string());
            let x = left + (tile.left - bounds.left) as f32 * scale;
            let y = top + (tile.top - bounds.top) as f32 * scale;
            let mut tile = view()
                .absolute()
                .w(px((tile.right - tile.left) as f32 * scale))
                .h(px((tile.bottom - tile.top) as f32 * scale))
                .left(move || {
                    px(x + self
                        .drag
                        .get()
                        .filter(|drag| drag.index == index)
                        .map_or(0.0, |drag| drag.delta[0]))
                })
                .top(move || {
                    px(y + self
                        .drag
                        .get()
                        .filter(|drag| drag.index == index)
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
                        start: [event.page.x.0, event.page.y.0],
                        delta: [0.0; 2],
                    }));
                })
                .on_responder_move(move |event: &ResponderEvent| {
                    self.drag.update(|drag| {
                        if let Some(drag) = drag {
                            drag.delta = [
                                event.page.x.0 - drag.start[0],
                                event.page.y.0 - drag.start[1],
                            ];
                        }
                    });
                })
                .on_responder_release(move |event: &ResponderEvent| {
                    if let Some(drag) = self.drag.get_untracked() {
                        let dx = ((event.page.x.0 - drag.start[0]) / scale).round() as i32;
                        let dy = ((event.page.y.0 - drag.start[1]) / scale).round() as i32;
                        self.draft.update(|draft| {
                            if let Some(draft) = draft {
                                let point = &mut draft.placements[drag.index].offset;
                                point.x = point.x.saturating_add(dx).clamp(-1_000_000, 1_000_000);
                                point.y = point.y.saturating_add(dy).clamp(-1_000_000, 1_000_000);
                                snap(&mut draft.placements, drag.index, (10.0 / scale) as i32);
                            }
                        });
                    }
                    self.drag.set(None);
                })
                .on_responder_terminate(move |_: &ResponderEvent| self.drag.set(None));
            for screen in &placement.monitors {
                tile = tile.child(
                    view()
                        .absolute()
                        .left(px((screen.left - desktop.left) as f32 * scale))
                        .top(px((screen.top - desktop.top) as f32 * scale))
                        .w(px((screen.right - screen.left) as f32 * scale))
                        .h(px((screen.bottom - screen.top) as f32 * scale))
                        .rounded(px(6.0))
                        .bg(move || theme().secondary)
                        .pointer_events(PointerEvents::None),
                );
            }
            canvas = canvas.child(tile.child(text(name).text_color(move || theme().foreground)));
        }
        for (index, placement) in draft.placements.iter().enumerate() {
            for other in &draft.placements[index + 1..] {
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
                            .bg(move || theme().foreground)
                            .opacity(move || if self.drag.get().is_some() { 0.0 } else { 0.7 })
                            .pointer_events(PointerEvents::None),
                    );
                }
            }
        }
        panel = panel.child(canvas);
        for device in devices.iter().filter(|device| !device.own) {
            let Ok(key) = device.id.parse() else { continue };
            if draft
                .placements
                .iter()
                .any(|placement| placement.node == key)
            {
                continue;
            }
            let id = device.id.clone();
            let label = peer_label(devices, &id);
            if let Some(monitors) = status.display_sizes.get(&key).cloned()
                && let Some(screen) = Rect::bounds(&monitors)
            {
                panel = panel.child(control(format!("加入布局 · {label}"), move || {
                    self.draft.update(|draft| {
                        if let Some(draft) = draft {
                            draft.placements.push(Placement {
                                node: key,
                                monitors: monitors.clone(),
                                offset: Point::new(
                                    bounds.right - screen.left,
                                    bounds.top - screen.top,
                                ),
                            });
                        }
                    });
                }));
            } else {
                panel = panel.child(control(
                    format!("读取屏幕尺寸 · {label}"),
                    move || {
                        ui.send(node::Action::DesktopInput(Action::Refresh(id.clone())));
                    },
                ));
            }
        }
        panel
            .child(
                view()
                    .flex_row()
                    .gap_2()
                    .child(control("保存布局", move || {
                        if draft.placements.len() < 2 {
                            ui.message.set("请先加入另一台设备。".into());
                            return;
                        }
                        if miopunch_native_probe::desktop_input::Arrangement::new(
                            draft.placements.clone(),
                        )
                        .is_err()
                        {
                            ui.message
                                .set("屏幕摆放有重叠或超出范围，请调整后保存。".into());
                            return;
                        }
                        let (done, saved) = oneshot::channel();
                        ui.send(node::Action::DesktopInput(Action::Save {
                            placements: draft.placements.clone(),
                            version: draft.version,
                            done,
                        }));
                        let submitted = draft.clone();
                        spawn(async move {
                            if matches!(saved.await, Ok(Ok(())))
                                && self.draft.get_untracked().as_ref() == Some(&submitted)
                            {
                                self.draft.set(None);
                            }
                        });
                    }))
                    .child(control("取消编辑", move || {
                        self.drag.set(None);
                        self.draft.set(None);
                    })),
            )
            .into_element()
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

fn display(name: impl Into<String>, bounds: Rect, monitors: usize) -> AnyElement {
    view()
        .p_3()
        .gap_1()
        .rounded(px(8.0))
        .bg(move || theme().secondary)
        .child(text(name.into()))
        .child(text(format!(
            "{} × {} 像素 · {} 台显示器",
            bounds.right - bounds.left,
            bounds.bottom - bounds.top,
            monitors
        )))
        .into_element()
}

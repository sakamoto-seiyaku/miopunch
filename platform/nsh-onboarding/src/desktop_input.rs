use miopunch_native_probe::{
    desktop_input::{DesktopInputStatus, Edge, Rect},
    native_client::{ClientError, NativeClient},
};
use nsh_base::{input, theme};
use nsh_core::{element::AnyElement, prelude::*};

use crate::{Ui, control, name_and_short_id, node, short_id};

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
        }
    }
}

#[derive(Clone, Default, PartialEq)]
pub(crate) struct ViewState {
    input: DesktopInputStatus,
    error: Option<String>,
}

impl ViewState {
    pub(crate) fn read(
        client: &NativeClient,
        ready: bool,
        error: Option<String>,
    ) -> Self {
        if !ready {
            return Self::default();
        }
        Self {
            input: client.desktop_input_status(),
            error,
        }
    }
}

fn peer_label(devices: &[node::Device], id: &str) -> String {
    let Some(name) = devices
        .iter()
        .find(|device| device.id == id)
        .and_then(|device| device.display_name.as_deref())
    else {
        return short_id(id).to_owned();
    };
    if devices.iter().any(|device| {
        device.id != id
            && device
                .display_name
                .as_deref()
                .unwrap_or_else(|| short_id(&device.id))
                .eq_ignore_ascii_case(name)
    }) {
        name_and_short_id(id, Some(name))
    } else {
        name.to_owned()
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Panel {
    selected: Signal<Option<String>>,
    offset: Signal<String>,
}

impl Panel {
    pub(crate) fn new() -> Self {
        Self {
            selected: signal(None),
            offset: signal(String::new()),
        }
    }

    pub(crate) fn render(self, ui: Ui, snapshot: &node::Snapshot) -> AnyElement {
        let state = &snapshot.desktop_input;
        let status = &state.input;
        let label = |id: &str| peer_label(&snapshot.devices, id);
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
            pane = pane.child(text(format!("文件投放失败：{error}")));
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
            pane = pane.child(text(format!("正在控制 {}", label(&peer.to_string()))));
        }
        if let Some(peer) = status.controlled_by {
            pane = pane.child(text(format!("正由 {} 控制", label(&peer.to_string()))));
        }

        let Some(local) = snapshot.devices.iter().find(|device| device.own) else {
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
        let peers: Vec<_> = snapshot
            .devices
            .iter()
            .filter(|device| !device.own)
            .collect();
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
            let local_card = display("此设备", a, local.monitors.len());
            let remote_card = display(label(&peer.id), b, remote.monitors.len());
            diagram = if left || top {
                diagram.child(remote_card).child(local_card)
            } else {
                diagram.child(local_card).child(remote_card)
            };
            let saved_offset = if left || right { by - ay } else { bx - ax };
            pane = pane
                .child(diagram)
                .child(text(format!("已保存的边缘偏移：{saved_offset} 像素")));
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

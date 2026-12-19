//! Scheme E2 Daily Single-Layer Apple Sheets:
//! - `render_desk_mat_sheet`: 860px multi-screen rigid-body desk mat editor (real `desktop_input` drag/snap/save + force release; no fake edge damping)
//! - `render_clip_sheet`: 480px universal clipboard options (global switch + per-device allow/deny + honest read-only supported formats; no fake filter switches)
//! - `render_notif_sheet`: 480px cross-device notification options (`Root` + `Recent` dual subpages, real `notifications_v3` bindings)
//! - `render_device_sheet`: 480px per-device options & governance (`governance: false/true` dual subpages, real ACL / role / remote provider policy / diag / remove)
//! - `render_send_file_sheet`: 480px quick file send sheet (pick/drop & direct send, auto-closes to bottom live-activity capsule)

use std::rc::Rc;

use miocube_types::{
    NodeId,
    device::DeviceAction,
    host_ipc::{AclService, LocalApiAccessTier},
    notifications::NotificationPreviewPolicy as Preview,
};
use nsh_base::button;
use nsh_core::{
    Color,
    element::{AnyElement, dynamic, each, set_clipboard, when},
    prelude::*,
};

#[cfg(all(
    feature = "host-runtime",
    any(windows, test, not(feature = "host-runtime"))
))]
use miocube_native::desktop_input::{Arrangement, DesktopLayoutVersion, Placement};
#[cfg(not(feature = "host-runtime"))]
use miocube_types::desktop_input::{Arrangement, DesktopLayoutVersion, Placement};
#[cfg(any(windows, test, not(feature = "host-runtime")))]
use miocube_types::desktop_input::{Point as DeskPoint, Rect as DeskRect};
#[cfg(any(windows, test, not(feature = "host-runtime")))]
use nsh_core::{
    PointerEvents,
    element::{ClaimRequest, ResponderEvent, TouchClaim},
};
#[cfg(any(windows, test, not(feature = "host-runtime")))]
use tokio::sync::oneshot;

#[cfg(any(windows, test, not(feature = "host-runtime")))]
use crate::ui_icons::{UiIcon, icon_view};
use crate::{
    NotifSheetPage, Overlay, Route, Ui,
    node::{Action, Device, Snapshot},
    ui_kit::{
        ButtonVariant, Tone, UiPalette, action_button_sm, apple_group_card, apple_list_row,
        apple_seg_bar, apple_seg_item, apple_sheet, badge, grouped_node_id, inline_note,
        ios_switch,
    },
};

fn section_label(label: impl Into<String>, p: UiPalette) -> Text {
    text(label.into())
        .text_size(px(12.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(p.text_2)
}

fn row_title_desc(title: impl Into<String>, desc: impl Into<String>, p: UiPalette) -> View {
    view()
        .flex_col()
        .gap(px(2.0))
        .flex_1()
        .min_w(px(0.0))
        .child(
            text(title.into())
                .text_size(px(13.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.text_1),
        )
        .child(
            text(desc.into())
                .text_size(px(11.5))
                .text_color(p.text_3),
        )
}

#[cfg(any(windows, test, not(feature = "host-runtime")))]
fn wallpaper_palette(seed: &str) -> (Color, Color, Color) {
    let hash = seed
        .bytes()
        .fold(0u32, |acc, b| acc.wrapping_mul(31).wrapping_add(b as u32));
    match hash % 4 {
        0 => (
            rgb(0x1e3a5f).to_packed(),
            rgb(0x2c5e9e).to_packed(),
            rgb(0x5aa0d6).to_packed(),
        ),
        1 => (
            rgb(0x1f2437).to_packed(),
            rgb(0x374166).to_packed(),
            rgb(0x6379a8).to_packed(),
        ),
        2 => (
            rgb(0x2b2d42).to_packed(),
            rgb(0x4a557a).to_packed(),
            rgb(0x7e8db4).to_packed(),
        ),
        _ => (
            rgb(0x163047).to_packed(),
            rgb(0x28628a).to_packed(),
            rgb(0x4ba3b5).to_packed(),
        ),
    }
}

fn device_label(device: &Device) -> String {
    device
        .display_name
        .clone()
        .unwrap_or_else(|| crate::short_id(&device.id).to_owned())
}

fn device_management_available(s: &Snapshot) -> bool {
    crate::devices_v3::network_available(s)
        && !s.guest_mode
        && (!s.runtime_mode.is_service_attached()
            || (cfg!(windows) && s.service_access_tier == Some(LocalApiAccessTier::Admin)))
}

// ============================================================================
// 1. Desk Mat Sheet (860px) — Multi-Screen Rigid-Body Arrangement Editor
// ============================================================================

#[cfg(any(windows, test, not(feature = "host-runtime")))]
#[derive(Clone, Debug, PartialEq)]
struct DeskDraft {
    edit_session_id: u64,
    version: Option<DesktopLayoutVersion>,
    placements: Vec<Placement>,
}

#[cfg(any(windows, test, not(feature = "host-runtime")))]
#[derive(Clone, Copy, PartialEq)]
struct DeskDrag {
    index: usize,
    node: [u8; 32],
    start: [f32; 2],
    delta: [f32; 2],
}

#[cfg(any(windows, test, not(feature = "host-runtime")))]
#[derive(Clone, Copy, PartialEq)]
struct PanDrag {
    start: [f32; 2],
    origin: [f32; 2],
}

#[cfg(any(windows, test, not(feature = "host-runtime")))]
fn placement_rect(placement: &Placement) -> Option<DeskRect> {
    let bounds = DeskRect::bounds(&placement.monitors)?;
    Some(DeskRect::new(
        bounds.left + placement.offset.x,
        bounds.top + placement.offset.y,
        bounds.right + placement.offset.x,
        bounds.bottom + placement.offset.y,
    ))
}

#[cfg(any(windows, test, not(feature = "host-runtime")))]
fn snap_placements(placements: &mut [Placement], index: usize, tolerance: i32) {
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

#[cfg(any(windows, test, not(feature = "host-runtime")))]
fn auto_align_placements(placements: &mut [Placement], local_id: Option<&str>) {
    if placements.is_empty() {
        return;
    }
    // Keep local host first (leftmost), then align remaining hosts edge-to-edge horizontally.
    placements.sort_by_key(|pl| {
        let is_local = local_id.is_some_and(|lid| pl.node.to_string() == lid);
        (!is_local, pl.node)
    });
    let mut cursor_x: i32 = 0;
    for pl in placements.iter_mut() {
        let Some(bounds) = DeskRect::bounds(&pl.monitors) else {
            continue;
        };
        let width = bounds.right - bounds.left;
        let height = bounds.bottom - bounds.top;
        pl.offset = DeskPoint::new(cursor_x - bounds.left, -(bounds.top + height / 2));
        cursor_x = cursor_x.saturating_add(width);
    }
}

#[cfg(any(windows, test, not(feature = "host-runtime")))]
fn build_initial_draft(snapshot: &Snapshot, edit_session_id: u64) -> DeskDraft {
    let input = snapshot.desktop_input.status();
    let local_id = snapshot.devices.iter().find(|d| d.own).map(|d| d.id.clone());
    let placements = input.arrangement.as_ref().map_or_else(
        || {
            local_id
                .and_then(|id| {
                    let node = id.parse().ok()?;
                    let monitors = input.display_sizes.get(&node)?.clone();
                    (!monitors.is_empty()).then_some(vec![Placement {
                        node,
                        offset: DeskPoint::default(),
                        monitors,
                    }])
                })
                .unwrap_or_default()
        },
        |layout| layout.placements().to_vec(),
    );
    DeskDraft {
        edit_session_id,
        version: input.layout_version,
        placements,
    }
}

pub(crate) fn render_desk_mat_sheet(ui: Ui, p: UiPalette) -> AnyElement {
    let close = move || ui.close_overlay();

    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    {
        ui.state
            .with_untracked(|s| ui.desktop_input.open(ui, s));

        let session_counter = signal(1u64);
        let initial = ui
            .state
            .with_untracked(|s| build_initial_draft(s, 1u64));
        let draft = signal(initial);
        let drag: Signal<Option<DeskDrag>> = signal(None);
        let pan = signal([0.0_f32, 0.0_f32]);
        let pan_drag: Signal<Option<PanDrag>> = signal(None);
        let canvas_width = signal(780.0_f32);
        let notice: Signal<Option<String>> = signal(None);
        let saving = signal(false);

        let local_id = computed(move || {
            ui.state.with(|s| {
                s.devices
                    .iter()
                    .find(|d| d.own)
                    .map(|d| d.id.clone())
            })
        });
        let kvm_state = computed(move || {
            ui.state.with(|s| {
                let st = s.desktop_input.status();
                (
                    st.capable,
                    st.enabled,
                    st.controlling.is_some() || st.controlled_by.is_some(),
                    st.layout_pending_peers,
                )
            })
        });

        let top_bar = view()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .child(
                view()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        text("拖动主机组磁吸拼接 · 拖空白桌垫可整体平移")
                            .text_size(px(12.5))
                            .text_color(p.text_2),
                    )
                    .child(dynamic(move || {
                        let (_, _, _, pending) = kvm_state.get();
                        pending.map(|cnt| {
                            if cnt == 0 {
                                badge("布局已同步", Tone::Green, p)
                            } else {
                                badge(format!("{cnt} 台待同步"), Tone::Amber, p)
                            }
                        })
                    })),
            )
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(action_button_sm(
                        "自动排齐",
                        ButtonVariant::Secondary,
                        p,
                        move || {
                            let lid = local_id.get_untracked();
                            draft.update(|d| {
                                auto_align_placements(&mut d.placements, lid.as_deref());
                            });
                            pan.set([0.0, 0.0]);
                            notice.set(None);
                        },
                    ))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                text("共享键鼠")
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_2),
                            )
                            .child(dynamic(move || {
                                let (capable, enabled, _, _) = kvm_state.get();
                                ios_switch(
                                    Some(SharedString::from("开关共享键鼠")),
                                    move || enabled,
                                    !capable,
                                    false,
                                    move |next| {
                                        ui.send(Action::DesktopInput(
                                            crate::desktop_input::Action::Enable(next),
                                        ));
                                    },
                                    p,
                                )
                            })),
                    ),
            );

        // Main 348px Desk Mat Canvas
        let desk_canvas = dynamic(move || {
            let current = draft.get();
            let lid = local_id.get();
            let width = canvas_width.get().max(240.0);
            let height = 348.0_f32;
            let [pan_x, pan_y] = pan.get();

            let tiles: Vec<_> = current.placements.iter().filter_map(placement_rect).collect();
            let mut canvas = view()
                .relative()
                .w_full()
                .h(px(height))
                .rounded(px(18.0))
                .bg(rgb(0xeaedf2).to_packed())
                .border_1()
                .border_color(Color::rgba(15, 23, 42, 24))
                .shadow([BoxShadow {
                    inset: true,
                    offset_y: px(2.0),
                    blur: px(8.0),
                    color: Color::rgba(15, 23, 42, 18),
                    ..BoxShadow::default()
                }])
                .overflow_hidden()
                .on_layout(move |bounds: &Bounds<Points>| {
                    if bounds.size.width.0 >= 120.0
                        && (canvas_width.get_untracked() - bounds.size.width.0).abs() > 1.0
                    {
                        canvas_width.set(bounds.size.width.0);
                    }
                })
                // Drag blank mat to pan the entire layout
                .claim_touches(TouchClaim::on_move().ask(|req: &ClaimRequest| {
                    if req
                        .event
                        .gesture
                        .delta
                        .x
                        .0
                        .hypot(req.event.gesture.delta.y.0)
                        >= 3.0
                    {
                        req.claim();
                    }
                }))
                .on_responder_grant(move |ev: &ResponderEvent| {
                    if drag.get_untracked().is_none() {
                        pan_drag.set(Some(PanDrag {
                            start: [ev.page.x.0, ev.page.y.0],
                            origin: pan.get_untracked(),
                        }));
                    }
                })
                .on_responder_move(move |ev: &ResponderEvent| {
                    if let Some(pd) = pan_drag.get_untracked() {
                        let nx = (pd.origin[0] + ev.page.x.0 - pd.start[0]).clamp(-260.0, 260.0);
                        let ny = (pd.origin[1] + ev.page.y.0 - pd.start[1]).clamp(-140.0, 140.0);
                        pan.set([nx, ny]);
                    }
                })
                .on_responder_release(move |_: &ResponderEvent| {
                    pan_drag.set(None);
                })
                .on_responder_terminate(move |_: &ResponderEvent| {
                    pan_drag.set(None);
                });

            let Some(bounds) = DeskRect::bounds(&tiles) else {
                return canvas
                    .items_center()
                    .justify_center()
                    .child(
                        text("尚未读取到本机屏幕尺寸，请从下方托盘读取或等待同步。")
                            .text_size(px(13.0))
                            .text_color(p.text_2),
                    )
                    .into_element();
            };

            let bw = (bounds.right - bounds.left).max(1) as f32;
            let bh = (bounds.bottom - bounds.top).max(1) as f32;
            let scale = ((width - 84.0) / bw).min((height - 96.0) / bh).min(0.18);
            let origin_x = (width - bw * scale) * 0.5 + pan_x;
            let origin_y = (height - bh * scale) * 0.5 + 10.0 + pan_y;

            // Render each rigid host group
            for (index, placement) in current.placements.iter().enumerate() {
                let Some(tile_rect) = placement_rect(placement) else {
                    continue;
                };
                let Some(local_bounds) = DeskRect::bounds(&placement.monitors) else {
                    continue;
                };
                let host_id = placement.node.to_string();
                let is_local = lid.as_deref() == Some(host_id.as_str());
                let peer_key = placement.node;
                let node_bytes = *placement.node.as_bytes();
                let host_label = ui
                    .state
                    .with_untracked(|s| crate::peer_label(&s.devices, &host_id));
                let (c1, c2, c3) = wallpaper_palette(&host_id);
                let paused_stream = ui.state.with_untracked(|s| {
                    s.desktop_input
                        .status()
                        .suspended_for_stream
                        .contains(&peer_key)
                });

                let gx = origin_x + (tile_rect.left - bounds.left) as f32 * scale;
                let gy = origin_y + (tile_rect.top - bounds.top) as f32 * scale;
                let gw = ((tile_rect.right - tile_rect.left) as f32 * scale).max(60.0);
                let gh = ((tile_rect.bottom - tile_rect.top) as f32 * scale).max(40.0);

                let mut group = view()
                    .absolute()
                    .w(px(gw + 12.0))
                    .h(px(gh + 12.0))
                    .left(move || {
                        px(gx - 6.0
                            + drag
                                .get()
                                .filter(|d| d.index == index && d.node == node_bytes)
                                .map_or(0.0, |d| d.delta[0]))
                    })
                    .top(move || {
                        px(gy - 6.0
                            + drag
                                .get()
                                .filter(|d| d.index == index && d.node == node_bytes)
                                .map_or(0.0, |d| d.delta[1]))
                    })
                    .rounded(px(14.0))
                    .bg(if is_local {
                        Color::rgba(0, 122, 255, 22)
                    } else if paused_stream {
                        Color::rgba(255, 159, 10, 26)
                    } else {
                        Color::rgba(255, 255, 255, 160)
                    })
                    .border_1()
                    .border_color(if is_local {
                        Color::rgba(0, 122, 255, 92)
                    } else if paused_stream {
                        p.amber_border
                    } else {
                        Color::rgba(15, 23, 42, 28)
                    })
                    .claim_touches(TouchClaim::on_move().ask(|req: &ClaimRequest| {
                        if req
                            .event
                            .gesture
                            .delta
                            .x
                            .0
                            .hypot(req.event.gesture.delta.y.0)
                            >= 2.0
                        {
                            req.claim();
                        }
                    }))
                    .keep_touches(true)
                    .on_responder_grant(move |ev: &ResponderEvent| {
                        pan_drag.set(None);
                        drag.set(Some(DeskDrag {
                            index,
                            node: node_bytes,
                            start: [ev.page.x.0, ev.page.y.0],
                            delta: [0.0, 0.0],
                        }));
                    })
                    .on_responder_move(move |ev: &ResponderEvent| {
                        drag.update(|d| {
                            if let Some(d) = d
                                .as_mut()
                                .filter(|d| d.index == index && d.node == node_bytes)
                            {
                                d.delta = [ev.page.x.0 - d.start[0], ev.page.y.0 - d.start[1]];
                            }
                        });
                    })
                    .on_responder_release(move |ev: &ResponderEvent| {
                        let Some(active_drag) = drag
                            .get_untracked()
                            .filter(|d| d.index == index && d.node == node_bytes)
                        else {
                            return;
                        };
                        let dx = ((ev.page.x.0 - active_drag.start[0]) / scale).round() as i32;
                        let dy = ((ev.page.y.0 - active_drag.start[1]) / scale).round() as i32;
                        spawn(async move {
                            if drag.get_untracked() != Some(active_drag) {
                                return;
                            }
                            drag.set(None);
                            draft.update(|d| {
                                let Some(pl) = d
                                    .placements
                                    .get_mut(active_drag.index)
                                    .filter(|p| p.node.as_bytes() == &active_drag.node)
                                else {
                                    return;
                                };
                                pl.offset.x = pl.offset.x.saturating_add(dx).clamp(-1_000_000, 1_000_000);
                                pl.offset.y = pl.offset.y.saturating_add(dy).clamp(-1_000_000, 1_000_000);
                                snap_placements(
                                    &mut d.placements,
                                    active_drag.index,
                                    (14.0 / scale) as i32,
                                );
                            });
                            notice.set(None);
                        });
                    })
                    .on_responder_terminate(move |_: &ResponderEvent| {
                        if drag
                            .get_untracked()
                            .is_some_and(|d| d.index == index && d.node == node_bytes)
                        {
                            drag.set(None);
                        }
                    });

                // Render monitors inside rigid host group
                for (mi, mon) in placement.monitors.iter().enumerate() {
                    let mx = 6.0 + (mon.left - local_bounds.left) as f32 * scale;
                    let my = 6.0 + (mon.top - local_bounds.top) as f32 * scale;
                    let mw = ((mon.right - mon.left) as f32 * scale).max(36.0);
                    let mh = ((mon.bottom - mon.top) as f32 * scale).max(28.0);
                    let res = format!("{}×{}", mon.right - mon.left, mon.bottom - mon.top);

                    group = group.child(
                        view()
                            .absolute()
                            .left(px(mx))
                            .top(px(my))
                            .w(px(mw))
                            .h(px(mh))
                            .p(px(5.0))
                            .rounded(px(9.0))
                            .border(px(2.5))
                            .border_color(if is_local {
                                rgb(0x1d4f91).to_packed()
                            } else {
                                rgb(0x262b36).to_packed()
                            })
                            .bg_linear_to_br()
                            .gradient_from(c1)
                            .gradient_via(c2)
                            .gradient_to(c3)
                            .flex_col()
                            .justify_between()
                            .overflow_hidden()
                            .pointer_events(PointerEvents::None)
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        view()
                                            .px(px(5.0))
                                            .py(px(1.0))
                                            .rounded(px(4.0))
                                            .bg(Color::rgba(15, 23, 42, 160))
                                            .child(
                                                text(format!("{}", mi + 1))
                                                    .text_size(px(9.5))
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(Color::rgba(255, 255, 255, 255)),
                                            ),
                                    ),
                            )
                            .child(
                                (mh >= 48.0).then(|| {
                                    view()
                                        .w(relative(0.66))
                                        .h(px(14.0))
                                        .rounded(px(3.0))
                                        .bg(Color::rgba(255, 255, 255, 38))
                                        .self_center()
                                }),
                            )
                            .child(
                                (mw >= 74.0 && mh >= 42.0).then(|| {
                                    text(res)
                                        .text_size(px(9.0))
                                        .text_color(Color::rgba(255, 255, 255, 210))
                                        .self_end()
                                }),
                            ),
                    );
                }

                // Floating top host capsule tag + undock `×` for remote hosts
                let mut tag = view()
                    .absolute()
                    .top(px(-26.0))
                    .left(px(4.0))
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .px(px(9.0))
                    .py(px(3.0))
                    .rounded_full()
                    .bg(if is_local { p.accent } else { Color::rgba(255, 255, 255, 255) })
                    .border_1()
                    .border_color(if is_local {
                        p.accent
                    } else {
                        Color::rgba(15, 23, 42, 24)
                    })
                    .shadow([BoxShadow {
                        offset_y: px(2.0),
                        blur: px(6.0),
                        color: Color::rgba(15, 23, 42, 24),
                        ..BoxShadow::default()
                    }])
                    .child(
                        text(if is_local {
                            format!("{host_label} · 本机")
                        } else {
                            host_label
                        })
                        .text_size(px(11.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(if is_local { Color::rgba(255, 255, 255, 255) } else { p.text_1 }),
                    );

                if !is_local {
                    tag = tag.child(
                        button()
                            .accessibility_label(Some(SharedString::from("移出桌垫")))
                            .size(px(16.0))
                            .rounded_full()
                            .bg(p.bg_subtle)
                            .hover(|s| s.bg(p.red_soft))
                            .items_center()
                            .justify_center()
                            .on_press(move || {
                                draft.update(|d| {
                                    d.placements.retain(|pl| pl.node != peer_key);
                                });
                                notice.set(None);
                            })
                            .child(
                                text("×")
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(p.text_2),
                            ),
                    );
                }

                group = group.child(tag);
                canvas = canvas.child(group);
            }

            // Shared-edge glowing blue seam lines
            for (i, a) in current.placements.iter().enumerate() {
                for b in &current.placements[i + 1..] {
                    let from = a.node;
                    let to = b.node;
                    for seam in a.shared_edges(b) {
                        let sx = origin_x + (seam.left - bounds.left) as f32 * scale;
                        let sy = origin_y + (seam.top - bounds.top) as f32 * scale;
                        let sw = ((seam.right - seam.left) as f32 * scale).max(3.0);
                        let sh = ((seam.bottom - seam.top) as f32 * scale).max(3.0);
                        let seam_color = ui.state.with_untracked(|s| {
                            let st = s.desktop_input.status();
                            if st.suspended_for_stream.contains(&from)
                                || st.suspended_for_stream.contains(&to)
                            {
                                p.amber
                            } else if st.enabled {
                                p.accent
                            } else {
                                p.dot_offline
                            }
                        });
                        canvas = canvas
                            .child(
                                view()
                                    .absolute()
                                    .left(px(sx - 3.5))
                                    .top(px(sy - 3.5))
                                    .w(px(sw + 7.0))
                                    .h(px(sh + 7.0))
                                    .rounded_full()
                                    .bg(Color::rgba(0, 122, 255, 64))
                                    .opacity(move || {
                                        if drag.get().is_some() {
                                            0.0_f32
                                        } else {
                                            1.0_f32
                                        }
                                    })
                                    .pointer_events(PointerEvents::None),
                            )
                            .child(
                                view()
                                    .absolute()
                                    .left(px(sx - 1.5))
                                    .top(px(sy - 1.5))
                                    .w(px(sw + 3.0))
                                    .h(px(sh + 3.0))
                                    .rounded_full()
                                    .bg(seam_color)
                                    .opacity(move || {
                                        if drag.get().is_some() {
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

            canvas.into_element()
        });

        // Bottom Undocked Devices Tray
        let undocked_tray = dynamic(move || {
            let placed_ids: Vec<String> = draft
                .with(|d| d.placements.iter().map(|pl| pl.node.to_string()).collect());
            let undocked: Vec<String> = ui.state.with(|s| {
                s.devices
                    .iter()
                    .filter(|d| !d.own && !placed_ids.contains(&d.id))
                    .map(|d| d.id.clone())
                    .collect()
            });

            let mut items_row = view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(8.0))
                .flex_1();

            if undocked.is_empty() {
                items_row = items_row.child(
                    text("全部电脑已在桌垫上 · 点击非本机标签上的 × 可暂时移出")
                        .text_size(px(12.0))
                        .text_color(p.text_3),
                );
            } else {
                for peer_id in undocked {
                    let Ok(peer_key) = peer_id.parse() else {
                        continue;
                    };
                    let peer_name = ui
                        .state
                        .with_untracked(|s| crate::peer_label(&s.devices, &peer_id));
                    let has_sizes = ui.state.with(|s| {
                        s.desktop_input
                            .status()
                            .display_sizes
                            .get(&peer_key)
                            .is_some_and(|m| !m.is_empty())
                    });
                    let pid_click = peer_id.clone();
                    items_row = items_row.child(
                        button()
                            .flex_row()
                            .items_center()
                            .gap(px(7.0))
                            .h(px(34.0))
                            .px(px(11.0))
                            .rounded(px(10.0))
                            .bg(p.bg_subtle)
                            .border_1()
                            .border_color(p.border)
                            .hover(|s| s.bg(p.accent_soft).border_color(p.accent_border))
                            .on_press(move || {
                                let monitors = ui.state.with_untracked(|s| {
                                    s.desktop_input
                                        .status()
                                        .display_sizes
                                        .get(&peer_key)
                                        .cloned()
                                });
                                if let Some(monitors) = monitors
                                    && let Some(screen) = DeskRect::bounds(&monitors)
                                {
                                    draft.update(|d| {
                                        if d.placements.iter().any(|pl| pl.node == peer_key) {
                                            return;
                                        }
                                        let right_edge = d
                                            .placements
                                            .iter()
                                            .filter_map(placement_rect)
                                            .map(|r| r.right)
                                            .max()
                                            .unwrap_or(0);
                                        let top_edge = d
                                            .placements
                                            .iter()
                                            .filter_map(placement_rect)
                                            .map(|r| r.top)
                                            .min()
                                            .unwrap_or(0);
                                        d.placements.push(Placement {
                                            node: peer_key,
                                            monitors,
                                            offset: DeskPoint::new(
                                                right_edge - screen.left,
                                                top_edge - screen.top,
                                            ),
                                        });
                                    });
                                    notice.set(None);
                                } else {
                                    ui.send(Action::DesktopInput(
                                        crate::desktop_input::Action::Refresh(pid_click.clone()),
                                    ));
                                    notice.set(Some(
                                        "正在向对端读取屏幕尺寸，请稍候片刻再点击「+ 放上桌」。"
                                            .into(),
                                    ));
                                }
                            })
                            .child(icon_view(UiIcon::Monitor, 14.0, p.text_2))
                            .child(
                                text(peer_name)
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_1),
                            )
                            .child(
                                text(if has_sizes {
                                    "+ 放上桌"
                                } else {
                                    "读取尺寸"
                                })
                                .text_size(px(11.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.accent),
                            ),
                    );
                }
            }

            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(12.0))
                .min_h(px(54.0))
                .px(px(14.0))
                .py(px(10.0))
                .rounded(px(14.0))
                .bg(p.bg_card)
                .border_1()
                .border_color(p.border)
                .child(
                    text("未入台电脑")
                        .text_size(px(12.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_2),
                )
                .child(items_row)
        });

        // Footer bar (no fake edge damping switch; real force release + save)
        let footer = view()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .child(
                view()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        text("快捷键：左 Ctrl＋左 Alt＋Esc 收回键鼠")
                            .text_size(px(12.0))
                            .text_color(p.text_3),
                    )
                    .child(action_button_sm(
                        "一键强制释放",
                        ButtonVariant::Danger,
                        p,
                        move || {
                            #[cfg(all(windows, feature = "host-runtime"))]
                            if let Some(next) = ui.worker.force_release_desktop_input() {
                                ui.state.update(|s| s.desktop_input = next);
                                ui.show_toast("已强制释放跨屏键鼠".into());
                                return;
                            }
                            ui.send(Action::DesktopInput(
                                crate::desktop_input::Action::ForceRelease,
                            ));
                            ui.show_toast("已发送强制释放键鼠请求".into());
                        },
                    )),
            )
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(action_button_sm(
                        "恢复已保存",
                        ButtonVariant::Secondary,
                        p,
                        move || {
                            let next_session = session_counter.get_untracked().wrapping_add(1);
                            session_counter.set(next_session);
                            let fresh = ui
                                .state
                                .with_untracked(|s| build_initial_draft(s, next_session));
                            draft.set(fresh);
                            pan.set([0.0, 0.0]);
                            notice.set(None);
                        },
                    ))
                    .child(
                        action_button_sm("保存布局", ButtonVariant::Primary, p, move || {
                            let d = draft.get_untracked();
                            if d.placements.len() < 2 {
                                notice.set(Some("请至少在桌垫上放置 2 台电脑后再保存。".into()));
                                return;
                            }
                            if Arrangement::new(d.placements.clone()).is_err() {
                                notice.set(Some(
                                    "屏幕摆放存在重叠或超出范围，请拖动调整或点击「自动排齐」。"
                                        .into(),
                                ));
                                return;
                            }
                            saving.set(true);
                            notice.set(None);
                            let (done, saved) = oneshot::channel();
                            ui.send(Action::DesktopInput(
                                crate::desktop_input::Action::Save {
                                    edit_session_id: d.edit_session_id,
                                    placements: d.placements.clone(),
                                    version: d.version,
                                    done,
                                },
                            ));
                            ui.owner.run(move || {
                                spawn(async move {
                                    let outcome = saved.await;
                                    let _ = saving.try_set(false);
                                    match outcome {
                                        Ok(Ok(_new_ver)) => {
                                            ui.show_toast("多屏布局已保存".into());
                                            ui.close_overlay();
                                        }
                                        Ok(Err(err)) => {
                                            let _ = notice.try_set(Some(err));
                                        }
                                        Err(_) => {
                                            let _ = notice.try_set(Some("布局保存已取消。".into()));
                                        }
                                    }
                                });
                            });
                        })
                        .disabled(move || saving.get()),
                    ),
            );

        apple_sheet("共享键鼠 · 多屏刚体桌垫", 860.0, None, close, p)
            .child(top_bar)
            .child(dynamic(move || {
                notice.get().map(|msg| inline_note(msg, Tone::Amber, p))
            }))
            .child(desk_canvas)
            .child(undocked_tray)
            .child(footer)
            .into_element()
    }

    #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
    {
        apple_sheet("共享键鼠 · 多屏刚体桌垫", 860.0, None, close, p)
            .child(
                apple_group_card(p).child(
                    apple_list_row(p, false).child(row_title_desc(
                        "当前平台暂不支持跨屏键鼠",
                        "多屏刚体桌垫布局与键鼠穿越能力目前仅在 Windows 桌面宿主可用。",
                        p,
                    )),
                ),
            )
            .into_element()
    }
}

// ============================================================================
// 2. Universal Clipboard Options Sheet (480px)
// ============================================================================

pub(crate) fn render_clip_sheet(ui: Ui, p: UiPalette) -> AnyElement {
    let close = move || ui.close_overlay();
    let clip_info = computed(move || {
        ui.state.with(|s| {
            s.clipboard
                .as_ref()
                .map(|c| (true, c.enabled(), c.allowed_count()))
                .unwrap_or((false, false, 0))
        })
    });
    let has_local_acl = computed(move || {
        ui.state.with(|s| {
            s.host_features
                .as_ref()
                .and_then(|f| f.local_acl.as_ref())
                .is_some_and(|acl| acl.services.iter().any(|r| r.service == AclService::Clipboard))
        })
    });
    let remote_peers = computed(move || {
        ui.state.with(|s| {
            s.devices
                .iter()
                .filter(|d| !d.own)
                .map(|d| d.id.clone())
                .collect::<Vec<_>>()
        })
    });

    apple_sheet("通用剪贴板选项", 480.0, None, close, p)
        .child(
            apple_group_card(p).child(
                apple_list_row(p, false)
                    .child(row_title_desc(
                        "启用通用剪贴板",
                        "在已放行的设备间实时接力复制内容",
                        p,
                    ))
                    .child(dynamic(move || {
                        let (present, enabled, _) = clip_info.get();
                        ios_switch(
                            Some(SharedString::from("启用通用剪贴板")),
                            move || enabled,
                            !present,
                            true,
                            move |next| ui.send(Action::ClipboardEnabled(next)),
                            p,
                        )
                    })),
            ),
        )
        .child(
            view()
                .flex_col()
                .gap(px(6.0))
                .child(section_label("按设备放行 / 禁止", p))
                .child(
                    when(has_local_acl, move || {
                        apple_group_card(p)
                            .child(when(
                                move || remote_peers.with(Vec::is_empty),
                                move || {
                                    apple_list_row(p, false).child(
                                        text("暂无其他成员设备，添加设备后可在此配置剪贴板互通。")
                                            .text_size(px(12.5))
                                            .text_color(p.text_3),
                                    )
                                },
                            ))
                            .child(each(remote_peers, String::clone, move |peer_sig, idx| {
                                let peer_id = peer_sig.get_untracked();
                                let peer_check = peer_id.clone();
                                let peer_toggle = peer_id.clone();
                                let name = computed(move || {
                                    peer_sig.with(|id| {
                                        ui.state.with(|s| crate::peer_label(&s.devices, id))
                                    })
                                });
                                let allowed = computed(move || {
                                    let Ok(node_id) = peer_check.parse::<NodeId>() else {
                                        return false;
                                    };
                                    ui.state.with(|s| {
                                        s.host_features
                                            .as_ref()
                                            .and_then(|f| f.local_acl.as_ref())
                                            .and_then(|acl| {
                                                acl.services
                                                    .iter()
                                                    .find(|r| r.service == AclService::Clipboard)
                                            })
                                            .is_some_and(|row| {
                                                row.peer_rules.get(&node_id) == Some(&true)
                                            })
                                    })
                                });
                                apple_list_row(p, false)
                                    .border_t(move || px(if idx.get() == 0 { 0.0 } else { 1.0 }))
                                    .border_t_color(p.border)
                                    .child(
                                        view()
                                            .flex_col()
                                            .gap(px(2.0))
                                            .flex_1()
                                            .min_w(px(0.0))
                                            .child(
                                                text(move || name.get())
                                                    .text_size(px(13.5))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(p.text_1),
                                            )
                                            .child(
                                                text(move || {
                                                    if allowed.get() {
                                                        "已允许双向互通"
                                                    } else {
                                                        "已禁止剪贴板同步"
                                                    }
                                                })
                                                .text_size(px(11.5))
                                                .text_color(p.text_3),
                                            ),
                                    )
                                    .child(ios_switch(
                                        Some(SharedString::from(format!(
                                            "切换 {} 剪贴板放行",
                                            name.get_untracked()
                                        ))),
                                        move || allowed.get(),
                                        false,
                                        true,
                                        move |next| {
                                            ui.send(Action::ClipboardAccess(
                                                peer_toggle.clone(),
                                                next,
                                            ));
                                        },
                                        p,
                                    ))
                            }))
                            .into_element()
                    })
                    .otherwise(move || crate::clipboard::panel(ui)),
                ),
        )
        // Honest read-only capability card (no fake format filter or file size limit switches!)
        .child(
            view()
                .flex_col()
                .gap(px(6.0))
                .child(section_label("当前支持的同步能力", p))
                .child(
                    apple_group_card(p)
                        .child(apple_list_row(p, false).child(row_title_desc(
                            "支持格式（只读说明）",
                            "纯文本 · HTML 片段 · PNG 图片 · 文件选区接力",
                            p,
                        )))
                        .child(apple_list_row(p, true).child(row_title_desc(
                            "端到端实时传递",
                            "剪贴板内容仅在已放行设备间点对点实时传递，不保存历史记录。",
                            p,
                        ))),
                ),
        )
        .into_element()
}

// ============================================================================
// 3. Cross-Device Notifications Sheet (480px, Root + Recent dual subpages)
// ============================================================================

pub(crate) fn render_notif_sheet(ui: Ui, page: NotifSheetPage, p: UiPalette) -> AnyElement {
    let close = move || ui.close_overlay();

    match page {
        NotifSheetPage::Root => {
            let unread = computed(move || ui.notification_badge_count());
            let initial_prefs = ui
                .preferences
                .with_untracked(|store| store.as_ref().map(|s| s.load()))
                .unwrap_or_default();
            let allow_dismiss = signal(initial_prefs.notif_allow_dismiss);
            let allow_reply = signal(initial_prefs.notif_allow_reply);

            let recent_entry = apple_group_card(p).child(
                button()
                    .w_full()
                    .bg(Color::TRANSPARENT)
                    .hover(|s| s.bg(p.bg_subtle))
                    .on_press(move || {
                        ui.overlay
                            .set(Some(Overlay::NotifOpts(NotifSheetPage::Recent)));
                    })
                    .child(
                        apple_list_row(p, false)
                            .w_full()
                            .child(
                                view()
                                    .flex_col()
                                    .items_start()
                                    .gap(px(2.0))
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .child(
                                        text("最近收到的通知（远端回复 / 清除）")
                                            .text_size(px(13.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text_1),
                                    )
                                    .child(
                                        text(move || {
                                            let n = unread.get();
                                            if n > 0 {
                                                format!("{n} 条可补操作 · 系统原生通知通道已就绪")
                                            } else {
                                                "系统原生通知通道已就绪".to_owned()
                                            }
                                        })
                                        .text_size(px(11.5))
                                        .text_color(p.text_3),
                                    ),
                            )
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(dynamic(move || {
                                        let n = unread.get();
                                        if n > 0 {
                                            badge(format!("{n} 条"), Tone::Blue, p)
                                        } else {
                                            badge("就绪", Tone::Green, p)
                                        }
                                    }))
                                    .child(text("›").text_size(px(15.0)).text_color(p.text_3)),
                            ),
                    ),
            );

            let core_opts = apple_group_card(p)
                .child(
                    apple_list_row(p, false)
                        .flex_col()
                        .items_stretch()
                        .gap(px(8.0))
                        .child(
                            text("隐私预览")
                                .text_size(px(13.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_1),
                        )
                        .child(dynamic(move || {
                            let cur = ui.notifications.preview.get();
                            apple_seg_bar(p)
                                .child(apple_seg_item(
                                    "始终显示",
                                    cur == Preview::Always,
                                    move || {
                                        ui.notifications.preview.set(Preview::Always);
                                        ui.refresh_notifications(None);
                                        if ui.preferences.with_untracked(Option::is_some) {
                                            ui.save_preference(|prefs| {
                                                prefs.notification_preview = Preview::Always;
                                            });
                                        }
                                    },
                                    p,
                                ))
                                .child(apple_seg_item(
                                    "解锁后预览",
                                    cur == Preview::WhenUnlocked,
                                    move || {
                                        ui.notifications.preview.set(Preview::WhenUnlocked);
                                        ui.refresh_notifications(None);
                                        if ui.preferences.with_untracked(Option::is_some) {
                                            ui.save_preference(|prefs| {
                                                prefs.notification_preview = Preview::WhenUnlocked;
                                            });
                                        }
                                    },
                                    p,
                                ))
                                .child(apple_seg_item(
                                    "仅显示来源",
                                    cur == Preview::Never,
                                    move || {
                                        ui.notifications.preview.set(Preview::Never);
                                        ui.refresh_notifications(None);
                                        if ui.preferences.with_untracked(Option::is_some) {
                                            ui.save_preference(|prefs| {
                                                prefs.notification_preview = Preview::Never;
                                            });
                                        }
                                    },
                                    p,
                                ))
                        })),
                )
                .child(
                    apple_list_row(p, true)
                        .child(row_title_desc(
                            "双向清除",
                            "一端划掉通知，另一端自动同步消失",
                            p,
                        ))
                        .child(ios_switch(
                            Some(SharedString::from("双向清除")),
                            move || allow_dismiss.get(),
                            false,
                            false,
                            move |next| {
                                allow_dismiss.set(next);
                                let reply = allow_reply.get_untracked();
                                ui.restore_notification_prefs(next, reply);
                                ui.refresh_notifications(None);
                                if ui.preferences.with_untracked(Option::is_some) {
                                    ui.save_preference(|prefs| prefs.notif_allow_dismiss = next);
                                }
                            },
                            p,
                        )),
                )
                .child(
                    apple_list_row(p, true)
                        .child(row_title_desc(
                            "快捷回复",
                            "收到消息提醒时可直接输入回复",
                            p,
                        ))
                        .child(ios_switch(
                            Some(SharedString::from("快捷回复")),
                            move || allow_reply.get(),
                            false,
                            false,
                            move |next| {
                                allow_reply.set(next);
                                let dismiss = allow_dismiss.get_untracked();
                                ui.restore_notification_prefs(dismiss, next);
                                ui.refresh_notifications(None);
                                if ui.preferences.with_untracked(Option::is_some) {
                                    ui.save_preference(|prefs| prefs.notif_allow_reply = next);
                                }
                            },
                            p,
                        )),
                );

            apple_sheet("跨设备通知选项", 480.0, None, close, p)
                .child(recent_entry)
                .child(core_opts)
                // Honest host-backed app blocklist & session receive/provide controls from notifications_v3
                .child(ui.notification_settings(p))
                .into_element()
        }
        NotifSheetPage::Recent => {
            let back: Rc<dyn Fn()> = Rc::new(move || {
                ui.overlay
                    .set(Some(Overlay::NotifOpts(NotifSheetPage::Root)));
            });
            let unread = computed(move || ui.notification_badge_count());
            let feedback = computed(move || ui.notifications.drawer.with(|d| d.feedback));

            apple_sheet(
                "最近通知 · 远端处理",
                480.0,
                Some(("通知选项".to_owned(), back)),
                close,
                p,
            )
            .child(
                text("通知默认直接弹出在系统原生通知栏；若错过了系统横幅，可在此补发远端回复或一键同步清除。")
                    .text_size(px(12.5))
                    .text_color(p.text_2),
            )
            .child(dynamic(move || {
                feedback.get().map(|msg| inline_note(msg, Tone::Blue, p))
            }))
            .child(dynamic(move || {
                let count = unread.get();
                if count == 0 {
                    apple_group_card(p)
                        .child(apple_list_row(p, false).child(row_title_desc(
                            "暂无待处理的远端通知",
                            "新通知会直接推送到你的系统原生通知中心。可在设备「•••」单机选项中勾选接收来源。",
                            p,
                        )))
                        .into_element()
                } else {
                    apple_group_card(p)
                        .child(
                            apple_list_row(p, false)
                                .child(row_title_desc(
                                    format!("当前有 {count} 条待处理通知"),
                                    "进入通知处理视图可直接发送远端快捷回复或同步清除。",
                                    p,
                                ))
                                .child(action_button_sm(
                                    "处理通知 ›",
                                    ButtonVariant::Primary,
                                    p,
                                    move || ui.overlay.set(Some(Overlay::Notifications)),
                                )),
                        )
                        .into_element()
                }
            }))
            .into_element()
        }
    }
}

// ============================================================================
// 4. Per-Device Options & Governance Sheet (480px, dual subpages)
// ============================================================================

pub(crate) fn render_device_sheet(ui: Ui, id: String, governance: bool, p: UiPalette) -> AnyElement {
    let close = move || ui.close_overlay();
    let id_lookup = id.clone();
    let dev_opt = ui
        .state
        .with_untracked(|s| s.devices.iter().find(|d| d.id == id_lookup).cloned());
    let Some(initial_dev) = dev_opt else {
        return apple_sheet("设备选项", 480.0, None, close, p)
            .child(inline_note("该设备已不在当前成员列表中。", Tone::Amber, p))
            .into_element();
    };
    let dev_name = device_label(&initial_dev);

    if governance {
        render_device_governance_subpage(ui, id, dev_name, p)
    } else {
        render_device_root_subpage(ui, id, dev_name, p)
    }
}

fn render_device_root_subpage(ui: Ui, id: String, dev_name: String, p: UiPalette) -> AnyElement {
    let close = move || ui.close_overlay();
    let id_state = id.clone();
    let dev_info = computed(move || {
        ui.state.with(|s| {
            let dev = s.devices.iter().find(|d| d.id == id_state)?.clone();
            let (path, online, _) = crate::devices_v3::device_connection(s, &dev);
            let vaddrs = crate::devices_v3::device_virtual_addresses(s, &dev);
            let node_id = dev.id.parse::<NodeId>().ok();
            let is_headless = node_id.is_some_and(|nid| {
                s.host_features
                    .as_ref()
                    .and_then(|f| f.remote_acl.as_ref())
                    .and_then(|acl| {
                        acl.services
                            .iter()
                            .find(|r| r.provider == nid && r.service == AclService::DesktopStream)
                    })
                    .is_some_and(|row| row.supported == Some(false))
            });
            let can_terminal = node_id.map_or(true, |nid| {
                s.host_features
                    .as_ref()
                    .and_then(|f| f.remote_acl.as_ref())
                    .and_then(|acl| {
                        acl.services
                            .iter()
                            .find(|r| r.provider == nid && r.service == AclService::Terminal)
                    })
                    .is_none_or(|row| {
                        row.supported != Some(false) && row.enabled != Some(false) && row.allowed
                    })
            });
            let ws_count = s
                .terminal_workspaces
                .get(&dev.id)
                .map(|w| w.workspaces.len())
                .unwrap_or(0);
            Some((
                dev,
                path,
                online,
                vaddrs,
                is_headless,
                can_terminal,
                ws_count,
            ))
        })
    });

    let id_stream = id.clone();
    let id_view_only = id.clone();
    let id_send = id.clone();
    let id_kvm = id.clone();
    let id_clip = id.clone();
    let id_files_acl = id.clone();
    let id_gov = id.clone();

    let is_headless_now = dev_info.with_untracked(|v| v.as_ref().is_some_and(|t| t.4));

    // Top identity & connection summary card
    let summary_card = apple_group_card(p).child(
        apple_list_row(p, false)
            .child(
                view()
                    .flex_col()
                    .gap(px(3.0))
                    .flex_1()
                    .min_w(px(0.0))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap(px(7.0))
                            .child(
                                view()
                                    .size(px(8.0))
                                    .rounded_full()
                                    .bg(move || {
                                        if dev_info.with(|v| v.as_ref().is_some_and(|t| t.2)) {
                                            p.green
                                        } else {
                                            p.dot_offline
                                        }
                                    }),
                            )
                            .child(
                                text(move || {
                                    dev_info.with(|v| {
                                        v.as_ref()
                                            .map(|t| t.1.clone())
                                            .unwrap_or_else(|| "离线".to_owned())
                                    })
                                })
                                .text_size(px(13.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_1),
                            )
                            .child(dynamic(move || {
                                let admin =
                                    dev_info.with(|v| v.as_ref().is_some_and(|t| t.0.administrator));
                                badge(
                                    if admin { "管理员" } else { "普通成员" },
                                    if admin { Tone::Blue } else { Tone::Neutral },
                                    p,
                                )
                            })),
                    )
                    .child(
                        text(format!("节点 ID：{}", crate::ui_kit::short_node_id(&id)))
                            .font_family("Consolas, monospace")
                            .text_size(px(11.5))
                            .text_color(p.text_3),
                    ),
            )
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child((!is_headless_now).then(|| {
                        let peer = id_stream.clone();
                        action_button_sm("看桌面", ButtonVariant::Primary, p, move || {
                            ui.close_overlay();
                            #[cfg(any(windows, test, not(feature = "host-runtime")))]
                            {
                                ui.desktop_stream.select_peer(peer.clone());
                                ui.send(Action::DesktopStream(
                                    crate::desktop_stream::Action::Open(peer.clone()),
                                ));
                            }
                            #[cfg(all(target_os = "android", feature = "host-runtime", not(test)))]
                            {
                                let label = ui
                                    .state
                                    .with_untracked(|s| crate::peer_label(&s.devices, &peer));
                                crate::device_services_v3::android_watch_desktop(
                                    peer.clone(),
                                    label,
                                    ui.message,
                                );
                            }
                            #[cfg(all(
                                not(any(windows, test, not(feature = "host-runtime"))),
                                not(all(target_os = "android", feature = "host-runtime", not(test)))
                            ))]
                            {
                                let _ = &peer;
                                ui.show_toast("当前平台暂不支持桌面串流查看。".into());
                            }
                        })
                    }))
                    .child(action_button_sm(
                        "↑ 发文件",
                        ButtonVariant::Secondary,
                        p,
                        move || {
                            ui.overlay.set(Some(Overlay::SendFile {
                                peer: Some(id_send.clone()),
                            }));
                        },
                    )),
            ),
    );

    // Per-device continuity switches
    let mut exceptions_card = apple_group_card(p);
    let mut has_row = false;

    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    if !is_headless_now {
        let kvm_check_id = id_kvm.clone();
        let kvm_toggle_id = id_kvm.clone();
        let kvm_allowed = computed(move || {
            let Ok(vk) = kvm_check_id.parse() else {
                return false;
            };
            ui.state
                .with(|s| s.desktop_input.status().permitted_members.contains(&vk))
        });
        exceptions_card = exceptions_card.child(
            apple_list_row(p, has_row)
                .child(row_title_desc(
                    "共享键鼠",
                    "允许这台电脑与本机跨屏共享鼠标与键盘",
                    p,
                ))
                .child(ios_switch(
                    Some(SharedString::from("单机共享键鼠")),
                    move || kvm_allowed.get(),
                    false,
                    false,
                    move |next| {
                        ui.send(Action::DesktopInput(
                            crate::desktop_input::Action::Permit {
                                peer: kvm_toggle_id.clone(),
                                allowed: next,
                            },
                        ));
                    },
                    p,
                )),
        );
        has_row = true;
    }
    #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
    let _ = &id_kvm;

    // Universal Clipboard per-peer switch
    {
        let clip_check_id = id_clip.clone();
        let clip_toggle_id = id_clip.clone();
        let clip_allowed = computed(move || {
            let Ok(nid) = clip_check_id.parse::<NodeId>() else {
                return false;
            };
            ui.state.with(|s| {
                s.host_features
                    .as_ref()
                    .and_then(|f| f.local_acl.as_ref())
                    .and_then(|acl| {
                        acl.services
                            .iter()
                            .find(|r| r.service == AclService::Clipboard)
                    })
                    .is_some_and(|row| row.peer_rules.get(&nid) == Some(&true))
            })
        });
        exceptions_card = exceptions_card.child(
            apple_list_row(p, has_row)
                .child(row_title_desc(
                    "通用剪贴板",
                    "与这台设备双向互通复制内容",
                    p,
                ))
                .child(ios_switch(
                    Some(SharedString::from("单机通用剪贴板")),
                    move || clip_allowed.get(),
                    false,
                    true,
                    move |next| {
                        ui.send(Action::ClipboardAccess(clip_toggle_id.clone(), next));
                    },
                    p,
                )),
        );
        has_row = true;
    }

    // Honest per-device file receive ACL (C6: NOT fake auto-accept!)
    #[cfg(any(
        windows,
        test,
        all(not(target_os = "android"), not(feature = "host-runtime"))
    ))]
    {
        let files_check_id = id_files_acl.clone();
        let files_toggle_id = id_files_acl.clone();
        let files_allowed = computed(move || {
            ui.state
                .with(|s| s.files.allowed_peers.contains(&files_check_id))
        });
        exceptions_card = exceptions_card.child(
            apple_list_row(p, has_row)
                .child(row_title_desc(
                    "允许接收此设备的文件",
                    "关闭后将拒绝来自这台设备的文件发送请求",
                    p,
                ))
                .child(ios_switch(
                    Some(SharedString::from("允许接收此设备的文件")),
                    move || files_allowed.get(),
                    false,
                    false,
                    move |next| {
                        ui.send(Action::Files(crate::shares::Action::Access(
                            files_toggle_id.clone(),
                            next,
                        )));
                    },
                    p,
                )),
        );
        has_row = true;
    }
    #[cfg(not(any(
        windows,
        test,
        all(not(target_os = "android"), not(feature = "host-runtime"))
    )))]
    let _ = &id_files_acl;

    // View-only desktop stream row
    #[cfg(any(test, all(windows, feature = "host-runtime")))]
    if !is_headless_now {
        let vo_id = id_view_only.clone();
        exceptions_card = exceptions_card.child(
            button()
                .w_full()
                .bg(Color::TRANSPARENT)
                .hover(|s| s.bg(p.bg_subtle))
                .on_press(move || {
                    if let Ok(nid) = vo_id.parse::<NodeId>() {
                        ui.close_overlay();
                        ui.send(Action::DesktopStream(
                            crate::desktop_stream::Action::OpenViewOnly(nid),
                        ));
                    }
                })
                .child(
                    apple_list_row(p, has_row)
                        .w_full()
                        .child(row_title_desc(
                            "以「仅观看」方式看桌面",
                            "只看画面不发键鼠输入，适合演示旁观",
                            p,
                        ))
                        .child(text("›").text_size(px(15.0)).text_color(p.text_3)),
                ),
        );
    }
    #[cfg(not(any(test, all(windows, feature = "host-runtime"))))]
    let _ = (&id_view_only, has_row);

    // Optional Pro deep links (Dev / Mesh lenses when enabled)
    let pro_links = dynamic(move || {
        let show_dev = ui.dev_lens_enabled.get()
            && dev_info.with(|v| v.as_ref().is_some_and(|t| t.5));
        let vaddrs = if ui.mesh_lens_enabled.get() {
            dev_info.with(|v| v.as_ref().and_then(|t| t.3.clone()))
        } else {
            None
        };
        if !show_dev && vaddrs.is_none() {
            return None;
        }
        let mut grp = apple_group_card(p);
        let mut first = true;
        if show_dev {
            let ws_cnt = dev_info.with(|v| v.as_ref().map(|t| t.6).unwrap_or(0));
            grp = grp.child(
                button()
                    .w_full()
                    .bg(Color::TRANSPARENT)
                    .hover(|s| s.bg(p.bg_subtle))
                    .on_press(move || ui.navigate(Route::Dev))
                    .child(
                        apple_list_row(p, !first)
                            .w_full()
                            .child(row_title_desc(
                                "在「开发」中定位终端会话",
                                format!("当前 {ws_cnt} 个活跃会话"),
                                p,
                            ))
                            .child(text("›").text_size(px(15.0)).text_color(p.text_3)),
                    ),
            );
            first = false;
        }
        if let Some(addr) = vaddrs {
            let v4 = addr.ipv4.clone();
            let v6 = addr.ipv6.clone();
            let desc = match (&v4, &v6) {
                (Some(a), Some(b)) => format!("{a} · {b}"),
                (Some(a), None) => a.clone(),
                (None, Some(b)) => b.clone(),
                (None, None) => "等待地址分配".to_owned(),
            };
            grp = grp.child(
                apple_list_row(p, !first)
                    .child(row_title_desc("虚拟私网地址", desc, p))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(v6.map(|ip6| {
                                action_button_sm("复制 IPv6", ButtonVariant::Secondary, p, move || {
                                    set_clipboard(ip6.clone());
                                    ui.show_toast("已复制 IPv6 地址".into());
                                })
                            }))
                            .child(action_button_sm(
                                "进私网",
                                ButtonVariant::Soft,
                                p,
                                move || ui.navigate(Route::Mesh),
                            )),
                    ),
            );
        }
        Some(
            view()
                .flex_col()
                .gap(px(6.0))
                .child(section_label("按需专业深链", p))
                .child(grp),
        )
    });

    // Governance entry card
    let gov_card = apple_group_card(p).child(
        button()
            .w_full()
            .bg(Color::TRANSPARENT)
            .hover(|s| s.bg(p.bg_subtle))
            .on_press(move || {
                ui.overlay.set(Some(Overlay::DeviceSheet {
                    id: id_gov.clone(),
                    governance: true,
                }));
            })
            .child(
                apple_list_row(p, false)
                    .w_full()
                    .child(
                        view()
                            .flex_col()
                            .items_start()
                            .gap(px(2.0))
                            .flex_1()
                            .min_w(px(0.0))
                            .child(
                                text("高级权限与成员治理")
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_1),
                            )
                            .child(
                                text(move || {
                                    let admin = dev_info
                                        .with(|v| v.as_ref().is_some_and(|t| t.0.administrator));
                                    let role = if admin { "管理员" } else { "普通成员" };
                                    format!("{role} · 远程服务开关、链路测速与强移除")
                                })
                                .text_size(px(11.5))
                                .text_color(p.text_3),
                            ),
                    )
                    .child(text("›").text_size(px(15.0)).text_color(p.text_3)),
            ),
    );

    apple_sheet(format!("{dev_name} · 单机选项"), 480.0, None, close, p)
        .child(
            text("默认跟随上方全局开关；仅在需要给这台设备设例外时调整。")
                .text_size(px(12.0))
                .text_color(p.text_2),
        )
        .child(summary_card)
        .child(exceptions_card)
        .child(ui.notification_device(&id, p))
        .child(pro_links)
        .child(gov_card)
        .into_element()
}

fn render_device_governance_subpage(
    ui: Ui,
    id: String,
    dev_name: String,
    p: UiPalette,
) -> AnyElement {
    let close = move || ui.close_overlay();
    let id_back = id.clone();
    let back: Rc<dyn Fn()> = Rc::new(move || {
        ui.overlay.set(Some(Overlay::DeviceSheet {
            id: id_back.clone(),
            governance: false,
        }));
    });

    let confirm_role = signal(false);
    let confirm_remove = signal(false);

    let id_state = id.clone();
    let gov_state = computed(move || {
        ui.state.with(|s| {
            let target = s.devices.iter().find(|d| d.id == id_state).cloned();
            let can_manage = s.administrator && device_management_available(s);
            (target, can_manage, s.holds_genesis)
        })
    });

    // 1. Role Appointment / Demotion card
    let id_role = id.clone();
    let role_card = apple_group_card(p)
        .child(
            apple_list_row(p, false)
                .child(
                    view()
                        .flex_col()
                        .gap(px(2.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .child(
                            text("网络角色")
                                .text_size(px(13.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_1),
                        )
                        .child(
                            text(move || {
                                let is_admin = gov_state
                                    .with(|(t, _, _)| t.as_ref().is_some_and(|d| d.administrator));
                                if is_admin {
                                    "管理员 · 可审批新设备、修改网段与策略"
                                } else {
                                    "普通成员 · 仅使用日常与已授权能力"
                                }
                            })
                            .text_size(px(11.5))
                            .text_color(p.text_3),
                        ),
                )
                .child(dynamic(move || {
                    let (target, can_manage, _) = gov_state.get();
                    let is_admin = target.as_ref().is_some_and(|d| d.administrator);
                    action_button_sm(
                        if is_admin {
                            "降为普通成员"
                        } else {
                            "设为管理员"
                        },
                        ButtonVariant::Secondary,
                        p,
                        move || confirm_role.update(|v| *v = !*v),
                    )
                    .disabled(!can_manage || target.is_none())
                })),
        )
        .child(when(confirm_role, move || {
            let id_exec = id_role.clone();
            dynamic(move || {
                let (target, can_manage, holds_genesis) = gov_state.get();
                let is_admin = target.as_ref().is_some_and(|d| d.administrator);
                let action = if is_admin {
                    DeviceAction::DemoteAdministrator
                } else {
                    DeviceAction::AppointAdministrator
                };
                let note = if holds_genesis {
                    "本次角色变更需要创世签名，确认后将立即签署并同步。"
                } else {
                    "本机未持有创世凭据：将先保存提案，再由创世设备确认生效。"
                };
                let id_go = id_exec.clone();
                view()
                    .flex_col()
                    .gap(px(8.0))
                    .px(px(14.0))
                    .py(px(10.0))
                    .border_t_1()
                    .border_color(p.border)
                    .bg(p.bg_subtle)
                    .child(text(note).text_size(px(12.0)).text_color(p.text_2))
                    .child(
                        view()
                            .flex_row()
                            .gap(px(8.0))
                            .child(action_button_sm(
                                "取消",
                                ButtonVariant::Secondary,
                                p,
                                move || confirm_role.set(false),
                            ))
                            .child(
                                action_button_sm(
                                    if holds_genesis {
                                        "签名并执行"
                                    } else {
                                        "保存提案"
                                    },
                                    ButtonVariant::Primary,
                                    p,
                                    move || {
                                        confirm_role.set(false);
                                        ui.send(Action::Manage(id_go.clone(), action));
                                    },
                                )
                                .disabled(!can_manage),
                            ),
                    )
            })
        }));

    // 2. 6 Remote Provider Service Policies
    let provider_id = id.parse::<NodeId>().ok();
    let policy_items: [(AclService, &'static str); 6] = [
        (AclService::Files, "接收文件"),
        (AclService::DesktopStream, "桌面被观看"),
        (AclService::Terminal, "远程终端"),
        (AclService::Web, "内网网页代理"),
        (AclService::TcpForward, "TCP 端口转发"),
        (AclService::UdpForward, "UDP 端口转发"),
    ];

    let mut policies_card = apple_group_card(p);
    for (idx, (service, label)) in policy_items.into_iter().enumerate() {
        policies_card = policies_card.child(
            apple_list_row(p, idx > 0)
                .child(
                    view()
                        .flex_col()
                        .gap(px(2.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .child(
                            text(label)
                                .text_size(px(13.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_1),
                        )
                        .child(
                            text(move || {
                                let Some(pid) = provider_id else {
                                    return "节点 ID 无效".to_owned();
                                };
                                ui.state.with(|s| {
                                    let row = s
                                        .host_features
                                        .as_ref()
                                        .and_then(|f| f.remote_acl.as_ref())
                                        .and_then(|acl| {
                                            acl.services.iter().find(|r| {
                                                r.provider == pid && r.service == service
                                            })
                                        });
                                    match row {
                                        None => "尚未观察到此项服务记录".to_owned(),
                                        Some(r) if r.supported == Some(false) => {
                                            "对端平台不支持".to_owned()
                                        }
                                        Some(r) if r.enabled == Some(false) => {
                                            "对端未开启此服务".to_owned()
                                        }
                                        Some(r) if r.allowed => "已授权本机访问".to_owned(),
                                        Some(_) => "未授权本机访问".to_owned(),
                                    }
                                })
                            })
                            .text_size(px(11.5))
                            .text_color(p.text_3),
                        ),
                )
                .child(dynamic(move || {
                    let (_, can_manage, _) = gov_state.get();
                    let row = provider_id.and_then(|pid| {
                        ui.state.with(|s| {
                            s.host_features
                                .as_ref()?
                                .remote_acl
                                .as_ref()?
                                .services
                                .iter()
                                .find(|r| r.provider == pid && r.service == service)
                                .cloned()
                        })
                    });
                    let allowed = row.as_ref().is_some_and(|r| r.allowed);
                    let disabled = !can_manage
                        || row.is_none()
                        || row.as_ref().is_some_and(|r| r.supported == Some(false));
                    let rev = row.as_ref().and_then(|r| r.saved_revision);
                    ios_switch(
                        Some(SharedString::from(format!("远端策略 {label}"))),
                        move || allowed,
                        disabled,
                        false,
                        move |next| {
                            if let Some(pid) = provider_id {
                                ui.send(Action::SetRemoteProviderPolicy {
                                    provider: pid,
                                    service,
                                    allowed: next,
                                    expected_revision: rev,
                                });
                            }
                        },
                        p,
                    )
                })),
        );
    }

    // 3. Link diagnostics & throughput jump -> Overlay::Diag
    let diag_card = apple_group_card(p).child(
        button()
            .w_full()
            .bg(Color::TRANSPARENT)
            .hover(|s| s.bg(p.bg_subtle))
            .on_press(move || ui.overlay.set(Some(Overlay::Diag)))
            .child(
                apple_list_row(p, false)
                    .w_full()
                    .child(row_title_desc(
                        "链路质量与测速诊断",
                        "查看直连/中继延迟、网络检测与连接明细",
                        p,
                    ))
                    .child(text("›").text_size(px(15.0)).text_color(p.text_3)),
            ),
    );

    // 4. Inline strong removal confirmation (zero nested dialogs)
    let id_remove = id.clone();
    let name_remove = dev_name.clone();
    let remove_section = dynamic(move || {
        let (target, can_manage, holds_genesis) = gov_state.get();
        if !confirm_remove.get() {
            return apple_group_card(p)
                .child(
                    button()
                        .w_full()
                        .h(px(44.0))
                        .items_center()
                        .justify_center()
                        .bg(Color::TRANSPARENT)
                        .hover(|s| s.bg(p.red_soft))
                        .disabled(!can_manage || target.is_none())
                        .on_press(move || confirm_remove.set(true))
                        .child(
                            text("吊销凭据并强移除此设备…")
                                .text_size(px(13.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.red),
                        ),
                )
                .into_element();
        }
        let target_is_admin = target.as_ref().is_some_and(|d| d.administrator);
        let id_go = id_remove.clone();
        view()
            .flex_col()
            .gap(px(10.0))
            .p(px(14.0))
            .rounded(px(14.0))
            .bg(p.red_soft)
            .border_1()
            .border_color(p.red_border)
            .child(
                text(format!("确认强移除「{name_remove}」？"))
                    .text_size(px(13.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.red_ink),
            )
            .child(
                text(if target_is_admin && !holds_genesis {
                    "该设备为管理员：将先保存移除提案，需在保管创世凭据的设备上确认后吊销凭据。"
                } else {
                    "将立即吊销该设备凭据并广播移除记录，对方需重新申请或扫码才能再次加入。"
                })
                .text_size(px(12.0))
                .text_color(p.red_ink),
            )
            .child(
                text(format!("节点 ID：{}", grouped_node_id(&id_remove)))
                    .font_family("Consolas, monospace")
                    .text_size(px(11.0))
                    .text_color(p.text_2),
            )
            .child(
                view()
                    .flex_row()
                    .gap(px(8.0))
                    .child(
                        action_button_sm("取消", ButtonVariant::Secondary, p, move || {
                            confirm_remove.set(false);
                        })
                        .flex_1(),
                    )
                    .child(
                        action_button_sm("确认吊销并移除", ButtonVariant::Danger, p, move || {
                            confirm_remove.set(false);
                            ui.send(Action::Manage(id_go.clone(), DeviceAction::RemoveMember));
                            ui.close_overlay();
                        })
                        .flex_1()
                        .disabled(!can_manage),
                    ),
            )
            .into_element()
    });

    apple_sheet(
        "高级权限与成员治理",
        480.0,
        Some((dev_name.clone(), back)),
        close,
        p,
    )
    .child(role_card)
    .child(
        view()
            .flex_col()
            .gap(px(6.0))
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(section_label(
                        format!("远程调整「{dev_name}」对外开启的服务"),
                        p,
                    ))
                    .child(action_button_sm("刷新", ButtonVariant::Ghost, p, move || {
                        ui.send(Action::QueryRemoteProviderPolicies);
                    })),
            )
            .child(policies_card)
            .child(
                text("修改后会写入已签名策略账本；若对端当前离线，下次上线自动生效。")
                    .text_size(px(11.5))
                    .text_color(p.text_3),
            ),
    )
    .child(diag_card)
    .child(remove_section)
    .into_element()
}

// ============================================================================
// 5. Quick Send File Sheet (480px) — Pick/Drop & Direct Send
// ============================================================================

pub(crate) fn render_send_file_sheet(ui: Ui, peer: Option<String>, p: UiPalette) -> AnyElement {
    let close = move || ui.close_overlay();
    let default_peer = peer.clone().or_else(|| {
        ui.state.with_untracked(|s| {
            s.devices
                .iter()
                .find(|d| !d.own && crate::devices_v3::device_connection(s, d).1)
                .or_else(|| s.devices.iter().find(|d| !d.own))
                .map(|d| d.id.clone())
        })
    });
    let selected_peer = signal(default_peer);
    let locked_peer = peer.is_some();

    let sheet_title = match &peer {
        Some(pid) => ui
            .state
            .with_untracked(|s| format!("发给 {}", crate::peer_label(&s.devices, pid))),
        None => "发送文件".to_owned(),
    };

    // Windows auto-submit watcher: once Select(paths) lands a new selection_id, submit immediately
    // and close the sheet so the bottom Live Activity capsule tracks progress.
    #[cfg(windows)]
    let pending_submit: Signal<Option<(String, Option<u64>)>> = signal(None);
    #[cfg(windows)]
    {
        let current_sel = computed(move || ui.state.with(|s| s.files.selection_id()));
        effect(move || {
            let next_sel = current_sel.get();
            let pending = pending_submit.get_untracked();
            if let (Some((target, prev_sel)), Some(sel_id)) = (pending, next_sel)
                && Some(sel_id) != prev_sel
            {
                pending_submit.set(None);
                let name = ui
                    .state
                    .with_untracked(|s| crate::peer_label(&s.devices, &target));
                ui.send(Action::Files(crate::shares::Action::Submit {
                    selection: sel_id,
                    peer: target,
                }));
                ui.show_toast(format!("已开始向 {name} 发送文件"));
                ui.close_overlay();
            }
        });
    }

    let remote_peers = computed(move || {
        ui.state.with(|s| {
            s.devices
                .iter()
                .filter(|d| !d.own)
                .map(|d| (d.id.clone(), device_label(d)))
                .collect::<Vec<_>>()
        })
    });

    // Optional peer picker when opened without a pre-locked peer
    let peer_selector = (!locked_peer).then(|| {
        view()
            .flex_col()
            .gap(px(6.0))
            .child(section_label("选择接收设备", p))
            .child(dynamic(move || {
                let peers = remote_peers.get();
                if peers.is_empty() {
                    return inline_note("当前没有可发送的其他成员设备。", Tone::Neutral, p)
                        .into_element();
                }
                let active = selected_peer.get();
                let mut row = view().flex_row().flex_wrap().gap(px(6.0));
                for (pid, name) in peers {
                    let is_sel = active.as_deref() == Some(pid.as_str());
                    let pid_click = pid.clone();
                    row = row.child(
                        button()
                            .h(px(30.0))
                            .px(px(11.0))
                            .rounded_full()
                            .bg(if is_sel { p.accent } else { p.bg_card })
                            .border_1()
                            .border_color(if is_sel { p.accent } else { p.border })
                            .items_center()
                            .justify_center()
                            .on_press(move || selected_peer.set(Some(pid_click.clone())))
                            .child(
                                text(name)
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if is_sel { p.on_accent } else { p.text_1 }),
                            ),
                    );
                }
                row.into_element()
            }))
    });

    let body: AnyElement = {
        #[cfg(windows)]
        {
            let drag_over = signal(false);
            let launch_pick = move |dialog: nsh_core::file_dialog::OpenDialog| {
                let Some(target) = selected_peer.get_untracked() else {
                    ui.show_toast("请先选择一台接收设备".into());
                    return;
                };
                let prev_sel = ui.state.with_untracked(|s| s.files.selection_id());
                ui.owner.run(move || {
                    spawn(async move {
                        match nsh_core::element::pick_paths(dialog).await {
                            Ok(Some(paths)) if !paths.is_empty() => {
                                pending_submit.set(Some((target, prev_sel)));
                                ui.send(Action::Files(crate::shares::Action::Select(paths)));
                            }
                            Ok(_) => {}
                            Err(err) => {
                                ui.message.set(format!(
                                    "无法打开文件选择窗口：{}",
                                    crate::sanitize_diagnostic_text(&err.to_string())
                                ));
                            }
                        }
                    });
                });
            };

            view()
                .flex_col()
                .gap(px(12.0))
                .child(
                    button()
                        .accessibility_label(Some(SharedString::from("选择本机文件发送")))
                        .w_full()
                        .h(px(44.0))
                        .rounded(px(12.0))
                        .bg(p.accent)
                        .hover(|s| s.bg(p.accent_hover))
                        .items_center()
                        .justify_center()
                        .disabled(move || selected_peer.with(Option::is_none))
                        .on_press(move || {
                            launch_pick(nsh_core::file_dialog::OpenDialog::files().multiple(true));
                        })
                        .child(
                            text("选择本机文件发送…")
                                .text_size(px(14.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.on_accent),
                        ),
                )
                .child(
                    button()
                        .accessibility_label(Some(SharedString::from("选择文件夹发送")))
                        .w_full()
                        .h(px(38.0))
                        .rounded(px(11.0))
                        .bg(p.bg_card)
                        .border_1()
                        .border_color(p.border_strong)
                        .hover(|s| s.bg(p.bg_subtle))
                        .items_center()
                        .justify_center()
                        .disabled(move || selected_peer.with(Option::is_none))
                        .on_press(move || {
                            launch_pick(
                                nsh_core::file_dialog::OpenDialog::folders().multiple(true),
                            );
                        })
                        .child(
                            text("选择文件夹发送…")
                                .text_size(px(13.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_1),
                        ),
                )
                .child(
                    view()
                        .w_full()
                        .min_h(px(92.0))
                        .p(px(16.0))
                        .rounded(px(14.0))
                        .border_2()
                        .border_dashed()
                        .border_color(move || if drag_over.get() { p.green } else { p.border_strong })
                        .bg(move || if drag_over.get() { p.green_soft } else { p.bg_card })
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap(px(4.0))
                        .on_file_drag_enter(move |_: &nsh_core::element::FileDragEvent| {
                            drag_over.set(true);
                        })
                        .on_file_drag_leave(move || drag_over.set(false))
                        .on_file_drop(move |ev: &nsh_core::element::FileDropEvent| {
                            drag_over.set(false);
                            if let Some(target) = selected_peer.get_untracked() {
                                let prev_sel = ui.state.with_untracked(|s| s.files.selection_id());
                                pending_submit.set(Some((target, prev_sel)));
                                crate::shares::accept_drop(ui, ev);
                            }
                        })
                        .child(
                            text(move || {
                                if drag_over.get() {
                                    "↓ 松手立即发送"
                                } else {
                                    "也可直接将文件或文件夹拖放到此处"
                                }
                            })
                            .text_size(px(13.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(move || if drag_over.get() { p.green_ink } else { p.text_2 }),
                        )
                        .child(
                            text("选中后自动开始直传，可在窗口底部实时胶囊查看传输进度。")
                                .text_size(px(11.5))
                                .text_color(p.text_3),
                        ),
                )
                .child(
                    action_button_sm("查看全部传输记录 ›", ButtonVariant::Ghost, p, move || {
                        let target = selected_peer.get_untracked();
                        ui.open_files(target);
                    })
                    .self_end(),
                )
                .into_element()
        }

        #[cfg(all(target_os = "android", feature = "host-runtime", not(test)))]
        {
            view()
                .flex_col()
                .gap(px(12.0))
                .child(
                    button()
                        .accessibility_label(Some(SharedString::from("从相册或文件选取发送")))
                        .w_full()
                        .h(px(48.0))
                        .rounded(px(12.0))
                        .bg(p.accent)
                        .items_center()
                        .justify_center()
                        .disabled(move || selected_peer.with(Option::is_none))
                        .on_press(move || {
                            if let Some(target) = selected_peer.get_untracked() {
                                crate::device_services_v3::android_send_file(target, ui.message);
                                ui.close_overlay();
                            }
                        })
                        .child(
                            text("从相册或文件选取发送…")
                                .text_size(px(14.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.on_accent),
                        ),
                )
                .child(
                    action_button_sm("查看传输记录 ›", ButtonVariant::Ghost, p, move || {
                        ui.open_files(selected_peer.get_untracked());
                    })
                    .self_end(),
                )
                .into_element()
        }

        #[cfg(all(
            not(windows),
            any(
                test,
                all(not(target_os = "android"), not(feature = "host-runtime"))
            )
        ))]
        {
            let launch_pick = move |dialog: nsh_core::file_dialog::OpenDialog| {
                let target = selected_peer.get_untracked();
                ui.owner.run(move || {
                    spawn(async move {
                        match nsh_core::element::pick_paths(dialog).await {
                            Ok(Some(paths)) if !paths.is_empty() => {
                                ui.send(Action::Files(crate::shares::Action::Select(paths)));
                                ui.open_files(target);
                            }
                            Ok(_) => {}
                            Err(err) => {
                                ui.message.set(format!(
                                    "无法打开文件选择窗口：{}",
                                    crate::sanitize_diagnostic_text(&err.to_string())
                                ));
                            }
                        }
                    });
                });
            };

            view()
                .flex_col()
                .gap(px(10.0))
                .child(
                    button()
                        .accessibility_label(Some(SharedString::from("选择本机文件发送")))
                        .w_full()
                        .h(px(44.0))
                        .rounded(px(12.0))
                        .bg(p.accent)
                        .hover(|s| s.bg(p.accent_hover))
                        .items_center()
                        .justify_center()
                        .disabled(move || selected_peer.with(Option::is_none))
                        .on_press(move || {
                            launch_pick(nsh_core::file_dialog::OpenDialog::files().multiple(true));
                        })
                        .child(
                            text("选择本机文件发送…")
                                .text_size(px(14.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.on_accent),
                        ),
                )
                .child(
                    button()
                        .accessibility_label(Some(SharedString::from("选择文件夹发送")))
                        .w_full()
                        .h(px(38.0))
                        .rounded(px(11.0))
                        .bg(p.bg_card)
                        .border_1()
                        .border_color(p.border_strong)
                        .hover(|s| s.bg(p.bg_subtle))
                        .items_center()
                        .justify_center()
                        .disabled(move || selected_peer.with(Option::is_none))
                        .on_press(move || {
                            launch_pick(
                                nsh_core::file_dialog::OpenDialog::folders().multiple(true),
                            );
                        })
                        .child(
                            text("选择文件夹发送…")
                                .text_size(px(13.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_1),
                        ),
                )
                .child(
                    action_button_sm("查看全部传输记录 ›", ButtonVariant::Ghost, p, move || {
                        ui.open_files(selected_peer.get_untracked());
                    })
                    .self_end(),
                )
                .into_element()
        }

        #[cfg(all(
            not(windows),
            not(all(target_os = "android", feature = "host-runtime", not(test))),
            not(any(
                test,
                all(not(target_os = "android"), not(feature = "host-runtime"))
            ))
        ))]
        {
            let _ = &selected_peer;
            apple_group_card(p)
                .child(apple_list_row(p, false).child(row_title_desc(
                    "当前宿主暂未启用图形文件发送",
                    "请通过 Windows 或 Android 客户端，或使用 miocube 命令行发起文件传输。",
                    p,
                )))
                .into_element()
        }
    };

    apple_sheet(sheet_title, 480.0, None, close, p)
        .child(peer_selector)
        .child(body)
        .into_element()
}

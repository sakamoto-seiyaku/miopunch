//! Scheme E2 Daily Single-Layer Apple Sheets:
//! - `render_desk_mat_sheet`: 860px multi-screen rigid-body desk mat editor (real `desktop_input` drag/snap/save + force release; no fake edge damping)
//! - `render_remote_desktop_sheet`: 480px remote desktop host options (global switch + host auto-mute + per-device subtractive ACL)
//! - `render_clip_sheet`: 480px universal clipboard options (global switch + per-device allow/deny)
//! - `render_notif_sheet`: 480px cross-device notification options (`Root` + `Recent` dual subpages, real `notifications_v3` bindings)
//! - `render_device_sheet`: 480px per-device options & governance (`governance: false/true` dual subpages, real ACL / role / remote provider policy / diag / remove)
//! - `render_send_file_sheet`: 480px quick file send sheet (pick/drop & direct send, auto-closes to bottom live-activity capsule)

use std::rc::Rc;
#[cfg(all(
    not(target_os = "android"),
    any(windows, test, not(feature = "host-runtime"))
))]
use std::path::PathBuf;

use miocube_types::{
    NodeId, VerifyingKeyId,
    desktop_stream::{
        CUSTOM_MAX_BITRATE_PRESETS_MBPS, CUSTOM_MAX_FPS_PRESETS, PeerStreamCapsPatch,
    },
    device::DeviceAction,
    host_ipc::{AclService, LocalApiAccessTier},
    notifications::NotificationPreviewPolicy as Preview,
    virtual_network::{
        VirtualIpRuleDto, VirtualNetworkProto, VirtualNetworkRuleEffect,
        VirtualNetworkSelectorDto,
    },
};
use nsh_base::button;
#[cfg(all(
    not(target_os = "android"),
    any(windows, test, not(feature = "host-runtime"))
))]
use nsh_core::file_dialog::FileDialog;
use nsh_core::{
    Color,
    element::{AnyElement, dynamic, each, set_interval, when},
    prelude::*,
};

#[cfg(all(
    not(target_os = "android"),
    any(windows, test, not(feature = "host-runtime")),
    feature = "host-runtime"
))]
use miocube_native::native_client::FileReceiveFolder;
#[cfg(all(not(target_os = "android"), not(feature = "host-runtime")))]
use miocube_types::host_ipc::FileReceiveFolderDto as FileReceiveFolder;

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

use crate::ui_icons::{UiIcon, icon_view};
use crate::{
    NotifSheetPage, Overlay, Ui,
    diag_slots::{self, PeerHealthTone},
    node::{Action, Device, RemotePolicyTarget, Snapshot},
    theme_v4::PlatformSkin,
    ui_kit::{
        ButtonVariant, Tone, UiPalette, action_button_sm, action_button_xs, apple_group_card,
        apple_list_row, apple_seg_bar, apple_seg_item, apple_sheet, badge,
        fluent_content_dialog_sized, grouped_node_id, inline_note, ios_switch, m3_bottom_sheet,
    },
};

fn skin_daily_modal(
    ui: Ui,
    title: impl Into<String>,
    width: f32,
    close: impl Fn() + Clone + 'static,
    body: AnyElement,
    p: UiPalette,
) -> AnyElement {
    let title = title.into();
    match ui.skin() {
        PlatformSkin::FluentWin11 => {
            let close_btn = close.clone();
            let footer = view()
                .w_full()
                .flex_row()
                .justify_end()
                .child(action_button_sm("关闭", ButtonVariant::Secondary, p, close_btn))
                .into_element();
            fluent_content_dialog_sized(&p, title, width, body, footer, close)
        }
        PlatformSkin::Material3Android => m3_bottom_sheet(&p, Some(title), body, close),
        PlatformSkin::AppleDesktop => {
            apple_sheet(title, width, None, close, p).child(body).into_element()
        }
    }
}

#[cfg(all(
    not(target_os = "android"),
    any(windows, test, not(feature = "host-runtime")),
    feature = "host-runtime"
))]
fn chosen_directory(path: PathBuf) -> FileReceiveFolder {
    FileReceiveFolder::ChosenDirectory(path)
}

#[cfg(all(not(target_os = "android"), not(feature = "host-runtime")))]
fn chosen_directory(path: PathBuf) -> FileReceiveFolder {
    FileReceiveFolder::ChosenDirectory { path }
}

fn skin_group_card(skin: PlatformSkin, idx: usize, total: usize, p: UiPalette) -> View {
    if skin == PlatformSkin::Material3Android {
        crate::shell_android_v4::m3_expressive_card(idx, total, p)
            .flex_col()
            .border_1()
            .border_color(p.border)
    } else {
        apple_group_card(p)
    }
}

fn skin_switch(
    skin: PlatformSkin,
    label: Option<SharedString>,
    checked: impl Fn() -> bool + 'static,
    disabled: bool,
    blue: bool,
    on_toggle: impl Fn(bool) + 'static,
    p: UiPalette,
) -> AnyElement {
    if skin == PlatformSkin::Material3Android {
        crate::shell_android_v4::m3_switch(label, checked, disabled, on_toggle, p)
    } else {
        ios_switch(label, checked, disabled, blue, on_toggle, p)
    }
}

fn skin_seg_bar(skin: PlatformSkin, p: UiPalette) -> View {
    if skin == PlatformSkin::Material3Android {
        view()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .p(px(4.0))
            .rounded_full()
            .bg(p.bg_subtle)
            .border_1()
            .border_color(p.border)
    } else {
        apple_seg_bar(p)
    }
}

fn skin_seg_item(
    skin: PlatformSkin,
    label: impl AsRef<str>,
    active: bool,
    on_press: impl Fn() + 'static,
    p: UiPalette,
) -> AnyElement {
    if skin == PlatformSkin::Material3Android {
        let label = label.as_ref().to_owned();
        return button()
            .accessibility_label(Some(SharedString::from(label.clone())))
            .flex_1()
            .min_h(px(48.0))
            .px(px(12.0))
            .rounded_full()
            .items_center()
            .justify_center()
            .bg(if active {
                p.accent_soft
            } else {
                Color::TRANSPARENT
            })
            .when(active, |b| b.border_1().border_color(p.accent_border))
            .when(!active, |b| b.hover(move |s| s.bg(p.bg_hover)))
            .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
            .on_press(on_press)
            .child(
                text(label)
                    .text_size(px(12.5))
                    .font_weight(if active {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(if active { p.accent } else { p.text_2 }),
            )
            .into_element();
    }
    apple_seg_item(label, active, on_press, p)
}

fn hide_daily_card_footer(ui: Ui, service: AclService, p: UiPalette) -> View {
    let label = crate::daily_card_label(service);
    let is_android = ui.skin() == PlatformSkin::Material3Android;
    let hide_btn = button()
        .accessibility_label(Some(SharedString::from(format!(
            "停用并从首页隐藏{label}"
        ))))
        .flex_shrink_0()
        .when(is_android, |b| {
            b.min_h(px(48.0))
                .px(px(14.0))
                .rounded_full()
                .items_center()
                .justify_center()
        })
        .when(!is_android, |b| {
            b.px(px(10.0)).py(px(6.0)).rounded(px(8.0))
        })
        .bg(p.bg_subtle)
        .border_1()
        .border_color(p.border)
        .hover(|s| s.bg(p.red_soft).border_color(p.red_border))
        .on_press(move || ui.request_hide_daily_card(service))
        .child(
            text("停用并从首页隐藏")
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.red_ink),
        );
    view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .pt(px(8.0))
        .border_t_1()
        .border_t_color(p.border)
        .child(
            text("不需要此能力时可停用并从首页收起，随时可通过顶栏找回")
                .text_size(px(11.5))
                .text_color(p.text_3)
                .flex_1(),
        )
        .child(hide_btn)
}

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
                                skin_switch(
                                    ui.skin(),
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

        // Main 348px Desk Mat Canvas: keep the outer pan responder mounted stably and apply
        // `pan.get()` reactively inside child `.left(...)` / `.top(...)` bindings so panning
        // never tears down the active touch responder.
        let dark = ui.is_dark();
        let height = 348.0_f32;
        let desk_canvas = view()
            .relative()
            .w_full()
            .h(px(height))
            .rounded(px(18.0))
            .bg(p.bg_subtle)
            .border_1()
            .border_color(p.border)
            .shadow([BoxShadow {
                inset: true,
                offset_y: px(2.0),
                blur: px(8.0),
                color: if dark {
                    Color::rgba(0, 0, 0, 56)
                } else {
                    Color::rgba(15, 23, 42, 18)
                },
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
            })
            .child(dynamic(move || {
                let current = draft.get();
                let lid = local_id.get();
                let width = canvas_width.get().max(240.0);

                let tiles: Vec<_> = current.placements.iter().filter_map(placement_rect).collect();
                let mut layer = view().absolute().inset_0();

                let Some(bounds) = DeskRect::bounds(&tiles) else {
                    return layer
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
                let origin_x = (width - bw * scale) * 0.5;
                let origin_y = (height - bh * scale) * 0.5 + 10.0;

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
                            let [pan_x, _] = pan.get();
                            px(gx + pan_x - 6.0
                                + drag
                                    .get()
                                    .filter(|d| d.index == index && d.node == node_bytes)
                                    .map_or(0.0, |d| d.delta[0]))
                        })
                        .top(move || {
                            let [_, pan_y] = pan.get();
                            px(gy + pan_y - 6.0
                                + drag
                                    .get()
                                    .filter(|d| d.index == index && d.node == node_bytes)
                                    .map_or(0.0, |d| d.delta[1]))
                        })
                        .rounded(px(14.0))
                        .bg(if is_local {
                            p.accent_soft
                        } else if paused_stream {
                            p.amber_soft
                        } else {
                            p.bg_card
                        })
                        .border_1()
                        .border_color(if is_local {
                            p.accent_border_strong
                        } else if paused_stream {
                            p.amber_border
                        } else {
                            p.border_strong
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
                                    pl.offset.x =
                                        pl.offset.x.saturating_add(dx).clamp(-1_000_000, 1_000_000);
                                    pl.offset.y =
                                        pl.offset.y.saturating_add(dy).clamp(-1_000_000, 1_000_000);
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
                                    p.accent
                                } else if dark {
                                    p.border_strong
                                } else {
                                    p.terminal_border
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
                                                .bg(Color::rgba(15, 23, 42, 174))
                                                .child(
                                                    text(format!("{}", mi + 1))
                                                        .text_size(px(9.5))
                                                        .font_weight(FontWeight::BOLD)
                                                        .text_color(p.stream_text),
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
                                            .text_color(p.stream_text)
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
                        .bg(if is_local { p.accent } else { p.bg_card })
                        .border_1()
                        .border_color(if is_local { p.accent } else { p.border_strong })
                        .shadow([BoxShadow {
                            offset_y: px(2.0),
                            blur: px(6.0),
                            color: if dark {
                                Color::rgba(0, 0, 0, 72)
                            } else {
                                Color::rgba(15, 23, 42, 24)
                            },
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
                            .text_color(if is_local { p.on_accent } else { p.text_1 }),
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
                    layer = layer.child(group);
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
                            layer = layer
                                .child(
                                    view()
                                        .absolute()
                                        .left(move || px(sx + pan.get()[0] - 3.5))
                                        .top(move || px(sy + pan.get()[1] - 3.5))
                                        .w(px(sw + 7.0))
                                        .h(px(sh + 7.0))
                                        .rounded_full()
                                        .bg(p.accent_border)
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
                                        .left(move || px(sx + pan.get()[0] - 1.5))
                                        .top(move || px(sy + pan.get()[1] - 1.5))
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

                layer.into_element()
            }));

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

        let body = view()
            .flex_col()
            .gap(px(12.0))
            .child(top_bar)
            .child(dynamic(move || {
                notice.get().map(|msg| inline_note(msg, Tone::Amber, p))
            }))
            .child(desk_canvas)
            .child(undocked_tray)
            .child(footer)
            .child(hide_daily_card_footer(ui, AclService::DesktopInput, p))
            .into_element();
        skin_daily_modal(ui, "共享键鼠 · 多屏刚体桌垫", 860.0, close, body, p)
    }

    #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
    {
        let skin = ui.skin();
        let body = view()
            .flex_col()
            .gap(px(12.0))
            .child(
                skin_group_card(skin, 0, 1, p).child(
                    apple_list_row(p, false).child(row_title_desc(
                        "当前平台暂不支持跨屏键鼠",
                        "多屏刚体桌垫布局与键鼠穿越能力目前仅在 Windows 桌面宿主可用。",
                        p,
                    )),
                ),
            )
            .child(hide_daily_card_footer(ui, AclService::DesktopInput, p))
            .into_element();
        skin_daily_modal(ui, "共享键鼠 · 多屏刚体桌垫", 860.0, close, body, p)
    }
}

// ============================================================================
// 1b. Remote Desktop Options Sheet (480px)
// ============================================================================

pub(crate) fn render_remote_desktop_sheet(ui: Ui, p: UiPalette) -> AnyElement {
    let close = move || ui.close_overlay();
    let skin = ui.skin();
    let stream_supported = computed(move || {
        ui.state.with(|s| {
            let acl_row = s
                .host_features
                .as_ref()
                .and_then(|f| f.local_acl.as_ref())
                .and_then(|acl| {
                    acl.services
                        .iter()
                        .find(|r| r.service == AclService::DesktopStream)
                });
            let supported = acl_row.map(|r| r.supported).unwrap_or(true);
            let live = crate::devices_v3::host_ready(s) && !s.network_paused;
            (supported, live)
        })
    });
    let stream_enabled = computed(move || {
        ui.state.with(|s| {
            let acl_row = s
                .host_features
                .as_ref()
                .and_then(|f| f.local_acl.as_ref())
                .and_then(|acl| {
                    acl.services
                        .iter()
                        .find(|r| r.service == AclService::DesktopStream)
                });
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            let enabled = acl_row
                .map(|r| r.enabled)
                .unwrap_or_else(|| s.desktop_stream.host_enabled_state());
            #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
            let enabled = acl_row.map(|r| r.enabled).unwrap_or(false);
            enabled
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

    #[allow(unused_mut)]
    let mut main_card = skin_group_card(skin, 0, 1, p).child(
        apple_list_row(p, false)
            .child(row_title_desc(
                "启用远程桌面",
                "开启后，同网正式成员可直接观看并操作本机桌面",
                p,
            ))
            .child(dynamic(move || {
                let (supported, live) = stream_supported.get();
                skin_switch(
                    skin,
                    Some(SharedString::from("启用远程桌面")),
                    move || stream_enabled.get(),
                    !supported || !live,
                    false,
                    move |next| {
                        ui.set_daily_service_enabled(AclService::DesktopStream, next);
                    },
                    p,
                )
            })),
    );

    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    {
        let mute_enabled = computed(move || ui.state.with(|s| s.desktop_stream.host_mute_enabled()));
        main_card = main_card.child(
            apple_list_row(p, true)
                .child(row_title_desc(
                    "别人看我桌面时自动静音本机扬声器",
                    "声音仅传给观看方，避免本机外放干扰",
                    p,
                ))
                .child(dynamic(move || {
                    let (supported, live) = stream_supported.get();
                    skin_switch(
                        skin,
                        Some(SharedString::from("别人看我桌面时自动静音本机扬声器")),
                        move || mute_enabled.get(),
                        !supported || !live,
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
                    )
                })),
        );
    }

    let body = view()
        .flex_col()
        .gap(px(12.0))
        .child(main_card)
        .child(
            view()
                .flex_col()
                .gap(px(6.0))
                .child(section_label("按设备放行 / 禁止", p))
                .child(
                    skin_group_card(skin, 0, 1, p)
                        .child(when(
                            move || remote_peers.with(Vec::is_empty),
                            move || {
                                apple_list_row(p, false).child(
                                    text("暂无其他设备，添加设备后可在此单独限制访问。")
                                        .text_size(px(12.5))
                                        .text_color(p.text_3),
                                )
                            },
                        ))
                        .child(each(remote_peers, String::clone, move |peer_sig, idx| {
                            let peer_id = peer_sig.get_untracked();
                            let peer_node_id = peer_id.parse::<NodeId>().ok();
                            let peer_check = peer_id.clone();
                            let name = computed(move || {
                                peer_sig.with(|id| {
                                    ui.state.with(|s| crate::peer_label(&s.devices, id))
                                })
                            });
                            let allowed = computed(move || {
                                ui.state.with(|s| {
                                    let row = s
                                        .host_features
                                        .as_ref()
                                        .and_then(|f| f.local_acl.as_ref())
                                        .and_then(|acl| {
                                            acl.services
                                                .iter()
                                                .find(|r| r.service == AclService::DesktopStream)
                                        });
                                    match (row, peer_node_id) {
                                        (Some(r), Some(node_id)) => {
                                            crate::settings_sheet_v4::acl_peer_allowed(
                                                r.members_default_allow,
                                                &r.peer_rules,
                                                &node_id,
                                            )
                                        }
                                        #[cfg(any(windows, test, not(feature = "host-runtime")))]
                                        _ => s.desktop_stream.host_allowed(&peer_check),
                                        #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
                                        _ => {
                                            let _ = &peer_check;
                                            false
                                        }
                                    }
                                })
                            });
                            let peer_disabled = computed(move || {
                                let (supported, live) = stream_supported.get();
                                !supported || !live || !stream_enabled.get() || peer_node_id.is_none()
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
                                                if !stream_enabled.get() {
                                                    "本机总开关已关"
                                                } else if allowed.get() {
                                                    "允许观看与操作本机桌面"
                                                } else {
                                                    "已禁止访问本机桌面"
                                                }
                                            })
                                            .text_size(px(11.5))
                                            .text_color(p.text_3),
                                        ),
                                )
                                .child(dynamic(move || {
                                    let disabled = peer_disabled.get();
                                    let a11y = SharedString::from(format!("切换 {} 远程桌面放行", name.get()));
                                    skin_switch(
                                        skin,
                                        Some(a11y),
                                        move || allowed.get(),
                                        disabled,
                                        false,
                                        move |next| {
                                            if let Some(nid) = peer_node_id {
                                                ui.send(Action::SetLocalServicePeerRule {
                                                    service: AclService::DesktopStream,
                                                    peer: nid,
                                                    allowed: next,
                                                });
                                            }
                                        },
                                        p,
                                    )
                                }))
                        })),
                ),
        )
        .child(hide_daily_card_footer(ui, AclService::DesktopStream, p))
        .into_element();
    skin_daily_modal(ui, "远程桌面选项", 480.0, close, body, p)
}

// ============================================================================
// 2. Universal Clipboard Options Sheet (480px)
// ============================================================================

pub(crate) fn render_clip_sheet(ui: Ui, p: UiPalette) -> AnyElement {
    let close = move || ui.close_overlay();
    let skin = ui.skin();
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

    let body = view()
        .flex_col()
        .gap(px(12.0))
        .child(
            skin_group_card(skin, 0, 1, p).child(
                apple_list_row(p, false)
                    .child(row_title_desc(
                        "启用通用剪贴板",
                        "在已放行的设备间实时接力复制内容",
                        p,
                    ))
                    .child(dynamic(move || {
                        let (present, enabled, _) = clip_info.get();
                        skin_switch(
                            skin,
                            Some(SharedString::from("启用通用剪贴板")),
                            move || enabled,
                            !present,
                            false,
                            move |next| {
                                ui.set_daily_service_enabled(AclService::Clipboard, next);
                            },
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
                        skin_group_card(skin, 0, 1, p)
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
                                                crate::settings_sheet_v4::acl_peer_allowed(
                                                    row.members_default_allow,
                                                    &row.peer_rules,
                                                    &node_id,
                                                )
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
                                    .child(skin_switch(
                                        skin,
                                        Some(SharedString::from(format!(
                                            "切换 {} 剪贴板放行",
                                            name.get_untracked()
                                        ))),
                                        move || allowed.get(),
                                        false,
                                        false,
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
        .child(
            text("支持文本、图片与文件选区，设备间端到端实时传递，不保存历史记录。")
                .text_size(px(12.0))
                .text_color(p.text_3)
                .px(px(2.0)),
        )
        .child(hide_daily_card_footer(ui, AclService::Clipboard, p))
        .into_element();
    skin_daily_modal(ui, "通用剪贴板选项", 480.0, close, body, p)
}

// ============================================================================
// 3. Cross-Device Notifications Sheet (480px, Root + Recent dual subpages)
// ============================================================================

pub(crate) fn render_notif_sheet(ui: Ui, page: NotifSheetPage, p: UiPalette) -> AnyElement {
    let close = move || ui.close_overlay();
    let skin = ui.skin();
    let is_android = skin == PlatformSkin::Material3Android;

    match page {
        NotifSheetPage::Root => {
            let unread = computed(move || ui.notification_badge_count());
            let mute_tick = signal(0u64);
            set_interval(std::time::Duration::from_secs(30), move || {
                mute_tick.update(|v| *v = v.wrapping_add(1));
            });
            let mute_state = computed(move || {
                let _ = mute_tick.get();
                (ui.is_muted_now(), ui.muted_remaining_minutes())
            });
            let initial_prefs = ui
                .preferences
                .with_untracked(|store| store.as_ref().map(|s| s.load()))
                .unwrap_or_default();
            let allow_dismiss = signal(initial_prefs.notif_allow_dismiss);
            let allow_reply = signal(initial_prefs.notif_allow_reply);

            let recent_entry = skin_group_card(skin, 0, 2, p).child(
                button()
                    .w_full()
                    .when(is_android, |b| b.min_h(px(48.0)))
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
                                    .child(
                                        (!is_android)
                                            .then(|| text("›").text_size(px(15.0)).text_color(p.text_3)),
                                    ),
                            ),
                    ),
            );

            let core_opts = skin_group_card(skin, 1, 2, p)
                .child(
                    apple_list_row(p, false)
                        .child(
                            view()
                                .flex_col()
                                .gap(px(2.0))
                                .flex_1()
                                .min_w(px(0.0))
                                .child(
                                    text("静音 30 分钟")
                                        .text_size(px(13.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.text_1),
                                )
                                .child(
                                    text(move || {
                                        let (muted, mins) = mute_state.get();
                                        if muted {
                                            format!("正在静音，剩余 {mins} 分钟 · 点击立即恢复")
                                        } else {
                                            "专注时 30 分钟内不弹出新通知".to_owned()
                                        }
                                    })
                                    .text_size(px(11.5))
                                    .text_color(p.text_3),
                                ),
                        )
                        .child(skin_switch(
                            skin,
                            Some(SharedString::from("静音 30 分钟")),
                            move || mute_state.with(|(muted, _)| *muted),
                            false,
                            false,
                            move |_next| {
                                ui.toggle_mute_30m();
                            },
                            p,
                        )),
                )
                .child(
                    apple_list_row(p, true)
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
                            skin_seg_bar(skin, p)
                                .child(skin_seg_item(
                                    skin,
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
                                .child(skin_seg_item(
                                    skin,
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
                                .child(skin_seg_item(
                                    skin,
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
                        .child(skin_switch(
                            skin,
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
                        .child(skin_switch(
                            skin,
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

            let notif_supported = computed(move || {
                ui.state.with(|s| {
                    let acl_row = s
                        .host_features
                        .as_ref()
                        .and_then(|f| f.local_acl.as_ref())
                        .and_then(|acl| {
                            acl.services
                                .iter()
                                .find(|r| r.service == AclService::Notifications)
                        });
                    let supported = acl_row.map(|r| r.supported).unwrap_or(true);
                    let live = crate::devices_v3::host_ready(s) && !s.network_paused;
                    (supported, live)
                })
            });
            let notif_enabled =
                computed(move || ui.daily_service_enabled(AclService::Notifications));
            let remote_peers = computed(move || {
                ui.state.with(|s| {
                    s.devices
                        .iter()
                        .filter(|d| !d.own)
                        .map(|d| d.id.clone())
                        .collect::<Vec<_>>()
                })
            });
            let per_device_acl = view()
                .flex_col()
                .gap(px(6.0))
                .child(section_label("按设备放行 / 禁止", p))
                .child(
                    skin_group_card(skin, 0, 1, p)
                        .child(when(
                            move || remote_peers.with(Vec::is_empty),
                            move || {
                                apple_list_row(p, false).child(
                                    text("暂无其他设备，添加设备后可在此单独限制通知同步。")
                                        .text_size(px(12.5))
                                        .text_color(p.text_3),
                                )
                            },
                        ))
                        .child(each(remote_peers, String::clone, move |peer_sig, idx| {
                            let peer_id = peer_sig.get_untracked();
                            let peer_node_id = peer_id.parse::<NodeId>().ok();
                            let name = computed(move || {
                                peer_sig.with(|id| {
                                    ui.state.with(|s| crate::peer_label(&s.devices, id))
                                })
                            });
                            let allowed = computed(move || {
                                ui.state.with(|s| {
                                    let row = s
                                        .host_features
                                        .as_ref()
                                        .and_then(|f| f.local_acl.as_ref())
                                        .and_then(|acl| {
                                            acl.services
                                                .iter()
                                                .find(|r| r.service == AclService::Notifications)
                                        });
                                    match (row, peer_node_id) {
                                        (Some(r), Some(node_id)) => {
                                            crate::settings_sheet_v4::acl_peer_allowed(
                                                r.members_default_allow,
                                                &r.peer_rules,
                                                &node_id,
                                            )
                                        }
                                        _ => false,
                                    }
                                })
                            });
                            let peer_disabled = computed(move || {
                                let (supported, live) = notif_supported.get();
                                !supported
                                    || !live
                                    || !notif_enabled.get()
                                    || peer_node_id.is_none()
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
                                                if !notif_enabled.get() {
                                                    "本机总开关已关"
                                                } else if allowed.get() {
                                                    "允许同步跨设备通知"
                                                } else {
                                                    "已禁止通知同步"
                                                }
                                            })
                                            .text_size(px(11.5))
                                            .text_color(p.text_3),
                                        ),
                                )
                                .child(dynamic(move || {
                                    let disabled = peer_disabled.get();
                                    let a11y = SharedString::from(format!(
                                        "切换 {} 通知同步放行",
                                        name.get()
                                    ));
                                    skin_switch(
                                        skin,
                                        Some(a11y),
                                        move || allowed.get(),
                                        disabled,
                                        false,
                                        move |next| {
                                            if let Some(nid) = peer_node_id {
                                                ui.send(Action::SetLocalServicePeerRule {
                                                    service: AclService::Notifications,
                                                    peer: nid,
                                                    allowed: next,
                                                });
                                            }
                                        },
                                        p,
                                    )
                                }))
                        })),
                );

            let top_cards = view()
                .flex_col()
                .gap(px(if is_android { 2.0 } else { 12.0 }))
                .child(recent_entry)
                .child(core_opts);

            let body = view()
                .flex_col()
                .gap(px(12.0))
                .child(top_cards)
                .child(per_device_acl)
                // Deduplicated host-backed provide switch, app blocklist & receive hidden-app controls
                .child(ui.notification_app_and_provider_controls(p))
                .child(hide_daily_card_footer(ui, AclService::Notifications, p))
                .into_element();
            skin_daily_modal(ui, "跨设备通知选项", 480.0, close, body, p)
        }
        NotifSheetPage::Recent => {
            let back: Rc<dyn Fn()> = Rc::new(move || {
                ui.overlay
                    .set(Some(Overlay::NotifOpts(NotifSheetPage::Root)));
            });
            let unread = computed(move || ui.notification_badge_count());
            let feedback = computed(move || ui.notifications.drawer.with(|d| d.feedback));
            let body = view()
                .flex_col()
                .gap(px(12.0))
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
                        skin_group_card(skin, 0, 1, p)
                            .child(apple_list_row(p, false).child(row_title_desc(
                                "暂无待处理的远端通知",
                                "新通知会直接推送到你的系统原生通知中心。可在设备「•••」单机选项中勾选接收来源。",
                                p,
                            )))
                            .into_element()
                    } else {
                        skin_group_card(skin, 0, 1, p)
                            .child(
                                apple_list_row(p, false)
                                    .child(row_title_desc(
                                        format!("当前有 {count} 条待处理通知"),
                                        "进入通知处理视图可直接发送远端快捷回复或同步清除。",
                                        p,
                                    ))
                                    .child(
                                        action_button_sm(
                                            if is_android { "处理通知" } else { "处理通知 ›" },
                                            ButtonVariant::Primary,
                                            p,
                                            move || ui.overlay.set(Some(Overlay::Notifications)),
                                        )
                                        .when(is_android, |b| b.min_h(px(48.0)).rounded_full()),
                                    ),
                            )
                            .into_element()
                    }
                }))
                .into_element();
            match skin {
                PlatformSkin::AppleDesktop => apple_sheet(
                    "最近通知 · 远端处理",
                    480.0,
                    Some(("通知选项".to_owned(), back)),
                    close,
                    p,
                )
                .child(body)
                .into_element(),
                PlatformSkin::Material3Android => {
                    let back_cancel = back.clone();
                    let back_btn = button()
                        .accessibility_label(Some(SharedString::from("返回通知选项")))
                        .self_start()
                        .min_h(px(48.0))
                        .px(px(14.0))
                        .rounded_full()
                        .bg(p.bg_subtle)
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .hover(|s| s.bg(p.bg_hover))
                        .focus_visible(move |s| s.outline(px(2.0)).outline_color(p.accent))
                        .on_press(move || back())
                        .child(icon_view(UiIcon::ArrowLeft, 18.0, p.accent))
                        .child(
                            text("返回通知选项")
                                .text_size(px(13.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.accent),
                        );
                    let wrapped = view()
                        .flex_col()
                        .gap(px(10.0))
                        .child(back_btn)
                        .child(body)
                        .into_element();
                    m3_bottom_sheet(
                        &p,
                        Some("最近通知 · 远端处理".to_owned()),
                        wrapped,
                        move || back_cancel(),
                    )
                }
                PlatformSkin::FluentWin11 => {
                    let back_btn = action_button_sm("← 返回通知选项", ButtonVariant::Ghost, p, move || back());
                    let wrapped = view()
                        .flex_col()
                        .gap(px(10.0))
                        .child(back_btn.self_start())
                        .child(body)
                        .into_element();
                    skin_daily_modal(ui, "最近通知 · 远端处理", 480.0, close, wrapped, p)
                }
            }
        }
    }
}

// ============================================================================
// 3b. Receive Files Options Sheet (480px)
// ============================================================================

pub(crate) fn render_files_sheet(ui: Ui, p: UiPalette) -> AnyElement {
    let close = move || ui.close_overlay();
    let skin = ui.skin();
    let files_supported = computed(move || {
        ui.state.with(|s| {
            let acl_row = s
                .host_features
                .as_ref()
                .and_then(|f| f.local_acl.as_ref())
                .and_then(|acl| acl.services.iter().find(|r| r.service == AclService::Files));
            let supported = acl_row.map(|r| r.supported).unwrap_or(true);
            let live = crate::devices_v3::host_ready(s) && !s.network_paused;
            (supported, live)
        })
    });
    let files_enabled = computed(move || ui.daily_service_enabled(AclService::Files));
    let remote_peers = computed(move || {
        ui.state.with(|s| {
            s.devices
                .iter()
                .filter(|d| !d.own)
                .map(|d| d.id.clone())
                .collect::<Vec<_>>()
        })
    });

    let folder_row: View = {
        #[cfg(all(
            not(target_os = "android"),
            not(target_arch = "wasm32"),
            any(windows, test, not(feature = "host-runtime"))
        ))]
        {
            let folder_info = computed(move || ui.state.with(|s| s.files.receive_folder_info()));
            let folder_err = computed(move || ui.state.with(|s| s.files.receive_folder_error()));
            let owner = ui.owner;
            let on_change = move || {
                owner.run(|| {
                    spawn(async move {
                        match FileDialog::new()
                            .title("选择文件保存位置")
                            .open_folder()
                            .await
                        {
                            Ok(Some(path)) => {
                                ui.send(Action::Files(crate::shares::Action::SetReceiveFolder(
                                    chosen_directory(path),
                                )));
                                ui.show_toast("已更新文件保存位置".to_owned());
                            }
                            Ok(None) => (),
                            Err(error) => {
                                ui.message.set(format!(
                                    "无法打开文件夹选择窗口：{}",
                                    crate::sanitize_diagnostic_text(&error.to_string())
                                ));
                            }
                        }
                    });
                });
            };
            let on_open = move || {
                if let Some((_, path)) = folder_info.get_untracked() {
                    let target = crate::shell_path(&path);
                    owner.run(|| {
                        spawn(async move {
                            if let Err(err) = nsh_core::element::open_path(target).await {
                                ui.message.set(format!(
                                    "无法打开保存目录：{}",
                                    crate::sanitize_diagnostic_text(&err.to_string())
                                ));
                            }
                        });
                    });
                }
            };
            apple_list_row(p, true)
                .child(
                    view()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.0))
                        .gap(px(2.0))
                        .child(
                            text("文件保存位置")
                                .text_size(px(13.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_1),
                        )
                        .child(
                            text(move || match folder_info.get() {
                                Some((true, path)) => crate::shell_path(&path).display().to_string(),
                                Some((false, path)) => format!(
                                    "系统下载目录（{}）",
                                    crate::shell_path(&path).display()
                                ),
                                None => folder_err
                                    .get()
                                    .map(|e| format!("读取失败：{}", crate::sanitize_diagnostic_text(&e)))
                                    .unwrap_or_else(|| "系统下载目录".to_owned()),
                            })
                            .text_size(px(11.5))
                            .text_color(p.text_3)
                            .truncate(),
                        ),
                )
                .child(
                    view()
                        .flex_row()
                        .flex_shrink_0()
                        .items_center()
                        .gap(px(6.0))
                        .child(when(
                            move || folder_info.with(Option::is_some),
                            move || {
                                action_button_xs("打开目录", ButtonVariant::Ghost, p, on_open)
                            },
                        ))
                        .child(when(
                            move || folder_info.with(|v| matches!(v, Some((true, _)))),
                            move || {
                                action_button_xs("恢复默认", ButtonVariant::Ghost, p, move || {
                                    ui.send(Action::Files(
                                        crate::shares::Action::SetReceiveFolder(
                                            FileReceiveFolder::SystemDownloads,
                                        ),
                                    ));
                                    ui.show_toast("已恢复系统下载目录".to_owned());
                                })
                            },
                        ))
                        .child(action_button_xs(
                            "更改…",
                            ButtonVariant::Secondary,
                            p,
                            on_change,
                        )),
                )
        }
        #[cfg(not(all(
            not(target_os = "android"),
            not(target_arch = "wasm32"),
            any(windows, test, not(feature = "host-runtime"))
        )))]
        {
            apple_list_row(p, true).child(row_title_desc(
                "文件保存位置",
                "由当前系统下载目录管理",
                p,
            ))
        }
    };

    let main_card = skin_group_card(skin, 0, 1, p)
        .child(
            apple_list_row(p, false)
                .child(row_title_desc(
                    "允许接收文件",
                    "开启后，同网正式成员可向本机发送文件，收件前会由你确认",
                    p,
                ))
                .child(dynamic(move || {
                    let (supported, live) = files_supported.get();
                    skin_switch(
                        skin,
                        Some(SharedString::from("允许接收文件")),
                        move || files_enabled.get(),
                        !supported || !live,
                        false,
                        move |next| ui.set_daily_service_enabled(AclService::Files, next),
                        p,
                    )
                })),
        )
        .child(folder_row);

    let body = view()
        .flex_col()
        .gap(px(12.0))
        .child(main_card)
        .child(
            view()
                .flex_col()
                .gap(px(6.0))
                .child(section_label("按设备放行 / 禁止", p))
                .child(
                    skin_group_card(skin, 0, 1, p)
                        .child(when(
                            move || remote_peers.with(Vec::is_empty),
                            move || {
                                apple_list_row(p, false).child(
                                    text("暂无其他设备，添加设备后可在此单独限制发件。")
                                        .text_size(px(12.5))
                                        .text_color(p.text_3),
                                )
                            },
                        ))
                        .child(each(remote_peers, String::clone, move |peer_sig, idx| {
                            let peer_id = peer_sig.get_untracked();
                            let peer_node_id = peer_id.parse::<NodeId>().ok();
                            let peer_check = peer_id.clone();
                            let name = computed(move || {
                                peer_sig.with(|id| {
                                    ui.state.with(|s| crate::peer_label(&s.devices, id))
                                })
                            });
                            let allowed = computed(move || {
                                ui.state.with(|s| {
                                    let row = s
                                        .host_features
                                        .as_ref()
                                        .and_then(|f| f.local_acl.as_ref())
                                        .and_then(|acl| {
                                            acl.services
                                                .iter()
                                                .find(|r| r.service == AclService::Files)
                                        });
                                    match (row, peer_node_id) {
                                        (Some(r), Some(node_id)) => {
                                            crate::settings_sheet_v4::acl_peer_allowed(
                                                r.members_default_allow,
                                                &r.peer_rules,
                                                &node_id,
                                            )
                                        }
                                        #[cfg(any(
                                            windows,
                                            target_os = "android",
                                            test,
                                            not(feature = "host-runtime")
                                        ))]
                                        _ => s.files.allowed_peers.contains(&peer_check),
                                        #[cfg(not(any(
                                            windows,
                                            target_os = "android",
                                            test,
                                            not(feature = "host-runtime")
                                        )))]
                                        _ => {
                                            let _ = &peer_check;
                                            false
                                        }
                                    }
                                })
                            });
                            let peer_disabled = computed(move || {
                                let (supported, live) = files_supported.get();
                                !supported || !live || !files_enabled.get() || peer_node_id.is_none()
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
                                                if !files_enabled.get() {
                                                    "本机总开关已关"
                                                } else if allowed.get() {
                                                    "允许向本机发送文件"
                                                } else {
                                                    "已禁止向本机发送文件"
                                                }
                                            })
                                            .text_size(px(11.5))
                                            .text_color(p.text_3),
                                        ),
                                )
                                .child(dynamic(move || {
                                    let disabled = peer_disabled.get();
                                    let a11y = SharedString::from(format!(
                                        "切换 {} 接收文件放行",
                                        name.get()
                                    ));
                                    skin_switch(
                                        skin,
                                        Some(a11y),
                                        move || allowed.get(),
                                        disabled,
                                        false,
                                        move |next| {
                                            if let Some(nid) = peer_node_id {
                                                ui.send(Action::SetLocalServicePeerRule {
                                                    service: AclService::Files,
                                                    peer: nid,
                                                    allowed: next,
                                                });
                                            }
                                        },
                                        p,
                                    )
                                }))
                        })),
                ),
        )
        .child(hide_daily_card_footer(ui, AclService::Files, p))
        .into_element();
    skin_daily_modal(ui, "接收文件选项", 480.0, close, body, p)
}

// ============================================================================
// 3c. Daily Cards Customize & Active-Session Confirm Hide Sheets
// ============================================================================

fn daily_card_icon(service: AclService) -> UiIcon {
    match service {
        AclService::DesktopInput => UiIcon::CrossScreen,
        AclService::DesktopStream => UiIcon::Monitor,
        AclService::Clipboard => UiIcon::Clipboard,
        AclService::Notifications => UiIcon::Bell,
        AclService::Files => UiIcon::File,
        _ => UiIcon::Devices,
    }
}

pub(crate) fn render_daily_cards_customize_sheet(ui: Ui, p: UiPalette) -> AnyElement {
    let close = move || ui.close_overlay();
    let skin = ui.skin();
    let mut list = skin_group_card(skin, 0, 1, p);
    for (idx, &service) in crate::daily_cards_for_platform().iter().enumerate() {
        let label = crate::daily_card_label(service);
        let icon = daily_card_icon(service);
        let visible = computed(move || !ui.is_daily_card_hidden(service));
        let enabled = computed(move || ui.daily_service_enabled(service));
        list = list.child(
            apple_list_row(p, idx > 0)
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(10.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .child(
                            view()
                                .size(px(28.0))
                                .rounded(px(8.0))
                                .flex_shrink_0()
                                .items_center()
                                .justify_center()
                                .bg(move || {
                                    if visible.get() && enabled.get() {
                                        p.accent
                                    } else {
                                        p.bg_subtle
                                    }
                                })
                                .child(dynamic(move || {
                                    let fg = if visible.get() && enabled.get() {
                                        p.on_accent
                                    } else {
                                        p.text_2
                                    };
                                    icon_view(icon, 14.0, fg)
                                })),
                        )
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
                                        if !visible.get() {
                                            "已停用并隐藏"
                                        } else if enabled.get() {
                                            "首页显示 · 运行中"
                                        } else {
                                            "首页显示 · 已关闭"
                                        }
                                    })
                                    .text_size(px(11.5))
                                    .text_color(p.text_3),
                                ),
                        ),
                )
                .child(skin_switch(
                    skin,
                    Some(SharedString::from(format!("在首页显示{label}"))),
                    move || visible.get(),
                    false,
                    false,
                    move |show| {
                        if show {
                            ui.restore_daily_card_fail_closed(service);
                        } else {
                            ui.request_hide_daily_card(service);
                        }
                    },
                    p,
                )),
        );
    }

    let body = view()
        .flex_col()
        .gap(px(12.0))
        .child(
            text("隐藏卡片会同步停用对应能力；重新放回首页时默认保持已关闭，由你按需开启。")
                .text_size(px(12.5))
                .text_color(p.text_2),
        )
        .child(list)
        .into_element();
    skin_daily_modal(ui, "首页协作卡片", 440.0, close, body, p)
}

pub(crate) fn render_confirm_hide_sheet(
    ui: Ui,
    service: AclService,
    reason: &'static str,
    p: UiPalette,
) -> AnyElement {
    let close = move || ui.close_overlay();
    let label = crate::daily_card_label(service);
    let body = view()
        .flex_col()
        .gap(px(12.0))
        .child(inline_note(reason, Tone::Amber, p))
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_end()
                .gap(px(8.0))
                .child(action_button_sm("取消", ButtonVariant::Secondary, p, close))
                .child(action_button_sm(
                    "仍停用并隐藏",
                    ButtonVariant::Danger,
                    p,
                    move || ui.hide_daily_card(service),
                )),
        )
        .into_element();
    skin_daily_modal(ui, format!("停用并隐藏「{label}」？"), 380.0, close, body, p)
}

// ============================================================================
// 4. Per-Device Options & Governance Sheet (480px, bidirectional ACL & Mesh)
// ============================================================================

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeviceSheetSubpage {
    Main,
    InboundAccess,
    LocalDevAndMesh,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RemoteTargetMode {
    LocalHost,
    AllMembers,
    SpecificPeer,
}

fn local_verifying_key(s: &Snapshot) -> Option<VerifyingKeyId> {
    s.devices
        .iter()
        .find(|d| d.own)
        .and_then(|d| d.id.parse::<NodeId>().ok())
        .map(|nid| VerifyingKeyId::from_bytes(*nid.as_bytes()))
}

fn has_vip_allow_rule(
    rules: &[VirtualIpRuleDto],
    peer: VerifyingKeyId,
    selector: &VirtualNetworkSelectorDto,
) -> bool {
    rules.iter().any(|r| {
        r.peer == peer
            && r.effect == VirtualNetworkRuleEffect::Allow
            && &r.selector == selector
    })
}

fn peer_cap_seg_item(
    label: impl AsRef<str>,
    active: bool,
    on_press: impl Fn() + 'static,
    p: UiPalette,
) -> AnyElement {
    let label = label.as_ref().to_owned();
    let a11y = label.clone();
    button()
        .accessibility_label(Some(SharedString::from(a11y)))
        .flex_1()
        .h(px(26.0))
        .px(px(4.0))
        .rounded(px(7.0))
        .items_center()
        .justify_center()
        .bg(if active {
            p.bg_card
        } else {
            Color::TRANSPARENT
        })
        .on_press(on_press)
        .child(
            text(label)
                .text_size(px(12.0))
                .font_weight(if active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::MEDIUM
                })
                .text_color(if active { p.text_1 } else { p.text_2 }),
        )
        .into_element()
}

fn device_sheet_health_pill(ui: Ui, peer_id: String, p: UiPalette) -> AnyElement {
    let id_badge = peer_id.clone();
    let badge_state = computed(move || diag_slots::peer_health_badge(ui, &id_badge));
    dynamic(move || {
        let b = badge_state.get();
        let (bg, border, ink) = match b.tone {
            PeerHealthTone::Normal => (p.green_soft, p.green_border, p.green_ink),
            PeerHealthTone::SlowRelay | PeerHealthTone::DegradedDirect => {
                (p.amber_soft, p.amber_border, p.amber_ink)
            }
            PeerHealthTone::Offline => (p.bg_subtle, p.border, p.text_2),
        };
        let pid = peer_id.clone();
        let a11y = format!("诊断连接：{}", b.label);
        button()
            .accessibility_label(Some(SharedString::from(a11y)))
            .flex_shrink_0()
            .flex_row()
            .items_center()
            .gap(px(3.0))
            .px(px(7.0))
            .py(px(2.0))
            .rounded_full()
            .bg(bg)
            .border_1()
            .border_color(border)
            .hover(|s| s.bg(p.bg_hover))
            .on_press(move || ui.open_diag(Some(pid.clone())))
            .child(
                text(b.label)
                    .text_size(px(11.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(ink),
            )
            .into_element()
    })
    .into_element()
}

fn inbound_stream_state(s: &Snapshot, peer_id: &str, peer_node_id: Option<NodeId>) -> (bool, bool, bool) {
    let row = s
        .host_features
        .as_ref()
        .and_then(|f| f.local_acl.as_ref())
        .and_then(|acl| {
            acl.services
                .iter()
                .find(|r| r.service == AclService::DesktopStream)
        });
    let supported = row.map(|r| r.supported).unwrap_or(true);
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    let local_enabled = row
        .map(|r| r.enabled)
        .unwrap_or_else(|| s.desktop_stream.host_enabled_state());
    #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
    let local_enabled = row.map(|r| r.enabled).unwrap_or(false);
    let allowed = match (row, peer_node_id) {
        (Some(r), Some(nid)) => crate::settings_sheet_v4::acl_peer_allowed(
            r.members_default_allow,
            &r.peer_rules,
            &nid,
        ),
        #[cfg(any(windows, test, not(feature = "host-runtime")))]
        _ => s.desktop_stream.host_allowed(peer_id),
        #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
        _ => {
            let _ = peer_id;
            false
        }
    };
    (supported, local_enabled, allowed)
}

#[cfg(any(windows, test, not(feature = "host-runtime")))]
fn inbound_kvm_state(s: &Snapshot, peer_id: &str, peer_node_id: Option<NodeId>) -> (bool, bool, bool) {
    let acl_row = s
        .host_features
        .as_ref()
        .and_then(|f| f.local_acl.as_ref())
        .and_then(|acl| {
            acl.services
                .iter()
                .find(|r| r.service == AclService::DesktopInput)
        });
    let supported = acl_row
        .map(|r| r.supported)
        .unwrap_or_else(|| s.desktop_input.status().capable);
    let local_enabled = acl_row
        .map(|r| r.enabled)
        .unwrap_or_else(|| s.desktop_input.status().enabled);
    let vk = peer_id.parse().ok();
    let allowed = match (acl_row, peer_node_id) {
        (Some(row), Some(node_id)) => crate::settings_sheet_v4::acl_peer_allowed(
            row.members_default_allow,
            &row.peer_rules,
            &node_id,
        ),
        _ => vk.is_some_and(|key| s.desktop_input.status().permitted_members.contains(&key)),
    };
    (supported, local_enabled, allowed)
}

fn inbound_clip_state(s: &Snapshot, peer_node_id: Option<NodeId>) -> (bool, bool, bool) {
    let acl_row = s
        .host_features
        .as_ref()
        .and_then(|f| f.local_acl.as_ref())
        .and_then(|acl| {
            acl.services
                .iter()
                .find(|r| r.service == AclService::Clipboard)
        });
    let supported = acl_row
        .map(|r| r.supported)
        .unwrap_or_else(|| s.clipboard.is_some());
    let local_enabled = acl_row
        .map(|r| r.enabled)
        .unwrap_or_else(|| s.clipboard.as_ref().is_some_and(|c| c.enabled()));
    let allowed = match (acl_row, peer_node_id) {
        (Some(row), Some(node_id)) => crate::settings_sheet_v4::acl_peer_allowed(
            row.members_default_allow,
            &row.peer_rules,
            &node_id,
        ),
        _ => false,
    };
    (supported, local_enabled, allowed)
}

#[cfg(any(
    windows,
    target_os = "android",
    test,
    not(feature = "host-runtime")
))]
fn inbound_files_state(s: &Snapshot, peer_id: &str, peer_node_id: Option<NodeId>) -> (bool, bool, bool) {
    let acl_row = s
        .host_features
        .as_ref()
        .and_then(|f| f.local_acl.as_ref())
        .and_then(|acl| acl.services.iter().find(|r| r.service == AclService::Files));
    let supported = acl_row.map(|r| r.supported).unwrap_or(true);
    let local_enabled = acl_row
        .map(|r| r.enabled)
        .unwrap_or_else(|| s.files.receiving_enabled());
    let allowed = match (acl_row, peer_node_id) {
        (Some(row), Some(node_id)) => crate::settings_sheet_v4::acl_peer_allowed(
            row.members_default_allow,
            &row.peer_rules,
            &node_id,
        ),
        _ => s.files.allowed_peers.iter().any(|p| p == peer_id),
    };
    (supported, local_enabled, allowed)
}

fn inbound_notif_state(s: &Snapshot, peer_node_id: Option<NodeId>) -> (bool, bool) {
    let row = s
        .host_features
        .as_ref()
        .and_then(|f| f.local_acl.as_ref())
        .and_then(|acl| {
            acl.services
                .iter()
                .find(|r| r.service == AclService::Notifications)
        });
    let local_enabled = row
        .map(|r| r.enabled)
        .unwrap_or(s.notifications.enabled);
    let allowed = peer_node_id.is_some_and(|nid| {
        row.is_some_and(|r| {
            crate::settings_sheet_v4::acl_peer_allowed(
                r.members_default_allow,
                &r.peer_rules,
                &nid,
            )
        })
    });
    (local_enabled, allowed)
}

fn inbound_daily_counts(
    s: &Snapshot,
    peer_id: &str,
    peer_node_id: Option<NodeId>,
    is_headless: bool,
) -> (usize, usize) {
    let mut allowed = 0usize;
    let mut total = 0usize;

    total += 1;
    if inbound_stream_state(s, peer_id, peer_node_id).2 {
        allowed += 1;
    }

    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    if !is_headless {
        total += 1;
        if inbound_kvm_state(s, peer_id, peer_node_id).2 {
            allowed += 1;
        }
    }
    #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
    let _ = is_headless;

    total += 1;
    if inbound_clip_state(s, peer_node_id).2 {
        allowed += 1;
    }

    #[cfg(any(
        windows,
        target_os = "android",
        test,
        not(feature = "host-runtime")
    ))]
    {
        total += 1;
        if inbound_files_state(s, peer_id, peer_node_id).2 {
            allowed += 1;
        }
    }

    total += 1;
    if inbound_notif_state(s, peer_node_id).1 {
        allowed += 1;
    }

    (allowed, total)
}

fn dispatch_inbound_daily_batch(
    ui: Ui,
    peer_id: &str,
    peer_node_id: Option<NodeId>,
    is_headless: bool,
    allowed: bool,
) {
    if let Some(nid) = peer_node_id {
        ui.send(Action::SetLocalServicePeerRule {
            service: AclService::DesktopStream,
            peer: nid,
            allowed,
        });
    } else {
        #[cfg(any(windows, test, not(feature = "host-runtime")))]
        ui.send(Action::DesktopStream(
            crate::desktop_stream::Action::Access(peer_id.to_owned(), allowed),
        ));
    }

    if !is_headless {
        let has_local_acl = ui.state.with_untracked(|s| {
            s.host_features
                .as_ref()
                .and_then(|f| f.local_acl.as_ref())
                .is_some()
        });
        if let Some(nid) = peer_node_id {
            ui.send(Action::SetLocalServicePeerRule {
                service: AclService::DesktopInput,
                peer: nid,
                allowed,
            });
        }
        #[cfg(any(windows, test, not(feature = "host-runtime")))]
        if !has_local_acl || peer_node_id.is_none() {
            ui.send(Action::DesktopInput(
                crate::desktop_input::Action::Permit {
                    peer: peer_id.to_owned(),
                    allowed,
                },
            ));
        }
        #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
        let _ = has_local_acl;
    }

    ui.send(Action::ClipboardAccess(peer_id.to_owned(), allowed));

    #[cfg(any(
        windows,
        target_os = "android",
        test,
        not(feature = "host-runtime")
    ))]
    if let Some(nid) = peer_node_id {
        ui.send(Action::SetLocalServicePeerRule {
            service: AclService::Files,
            peer: nid,
            allowed,
        });
    }

    if let Some(nid) = peer_node_id {
        ui.send(Action::SetLocalServicePeerRule {
            service: AclService::Notifications,
            peer: nid,
            allowed,
        });
    }
}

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

    // Ensure remote_acl (and local virtual-network ACL when Mesh lens is enabled) are loaded on open.
    let remote_acl_requested = signal(false);
    let local_vn_acl_requested = signal(false);
    effect(move || {
        let mesh_on = ui.mesh_lens_enabled.get();
        let (need_remote_acl, vn_enabled, need_local_vn_acl) = ui.state.with(|s| {
            let need_remote = s
                .host_features
                .as_ref()
                .and_then(|f| f.remote_acl.as_ref())
                .is_none();
            let vn_on = mesh_on && s.virtual_network.as_ref().is_some_and(|vn| vn.enabled);
            let local_vk = local_verifying_key(s);
            let need_local_vn = vn_on
                && !s
                    .acl_view()
                    .rules()
                    .is_some_and(|acl| Some(acl.provider) == local_vk);
            (need_remote, vn_on, need_local_vn)
        });
        if need_remote_acl && !remote_acl_requested.get_untracked() {
            remote_acl_requested.set(true);
            ui.send(Action::QueryRemoteProviderPolicies);
        }
        if !vn_enabled {
            local_vn_acl_requested.set(false);
        } else if need_local_vn_acl && !local_vn_acl_requested.get_untracked() {
            local_vn_acl_requested.set(true);
            ui.send(Action::RefreshVirtualNetworkAcl { provider: None });
        }
    });

    if governance {
        render_device_governance_subpage(ui, id, dev_name, p)
    } else {
        let subpage = signal(DeviceSheetSubpage::Main);
        dynamic(move || match subpage.get() {
            DeviceSheetSubpage::Main => {
                render_device_root_subpage(ui, id.clone(), dev_name.clone(), subpage, p)
            }
            DeviceSheetSubpage::InboundAccess => {
                render_device_inbound_subpage(ui, id.clone(), dev_name.clone(), subpage, p)
            }
            DeviceSheetSubpage::LocalDevAndMesh => {
                render_device_local_dev_mesh_subpage(ui, id.clone(), dev_name.clone(), subpage, p)
            }
        })
    }
}

fn render_device_root_subpage(
    ui: Ui,
    id: String,
    dev_name: String,
    subpage: Signal<DeviceSheetSubpage>,
    p: UiPalette,
) -> AnyElement {
    let close = move || ui.close_overlay();
    let id_state = id.clone();
    let dev_info = computed(move || {
        ui.state.with(|s| {
            let dev = s.devices.iter().find(|d| d.id == id_state)?.clone();
            let (_, online, _) = crate::devices_v3::device_connection(s, &dev);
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
            Some((dev, online, is_headless))
        })
    });

    let peer_node_id = id.parse::<NodeId>().ok();
    let is_headless_now = dev_info.with_untracked(|v| v.as_ref().is_some_and(|t| t.2));

    let id_stream = id.clone();
    let id_send = id.clone();
    let id_caps = id.clone();
    let id_caps_fps = id.clone();
    let id_caps_bitrate = id.clone();
    let id_inbound_cnt = id.clone();
    let id_gov = id.clone();
    let dev_name_title = dev_name.clone();

    // 1. Top summary_card: strictly single-line (no wrap), dot + name + health pill + [看桌面] + [↑ 发文件]
    let summary_card = apple_group_card(p).child(
        apple_list_row(p, false)
            .gap(px(8.0))
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(7.0))
                    .flex_1()
                    .min_w(px(0.0))
                    .child(
                        view()
                            .size(px(8.0))
                            .flex_shrink_0()
                            .rounded_full()
                            .bg(move || {
                                if dev_info.with(|v| v.as_ref().is_some_and(|t| t.1)) {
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
                                    .map(|t| device_label(&t.0))
                                    .unwrap_or_else(|| dev_name_title.clone())
                            })
                        })
                        .text_size(px(13.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_1)
                        .truncate()
                        .min_w(px(0.0))
                        .flex_shrink(1.0),
                    )
                    .child(device_sheet_health_pill(ui, id.clone(), p)),
            )
            .child(
                view()
                    .flex_row()
                    .flex_shrink_0()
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

    // 2. Outbound Remote Desktop per-peer upper-bound segmented controls (2 rows, zero orb preview, zero reset button)
    let peer_caps = computed(move || ui.peer_stream_caps(&id_caps));
    let remote_desktop_section = (!is_headless_now).then(|| {
        let seg_width = move || {
            px(if ui.devices_home.width.get() < 430.0 {
                236.0
            } else {
                288.0
            })
        };
        view()
            .flex_col()
            .gap(px(6.0))
            .child(section_label("远程桌面", p))
            .child(
                apple_group_card(p)
                    .child(
                        apple_list_row(p, false)
                            .gap(px(10.0))
                            .child(
                                text("最高帧率")
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_1)
                                    .flex_shrink_0(),
                            )
                            .child(dynamic(move || {
                                let cur = peer_caps.get().custom_max_fps;
                                let pid_default = id_caps_fps.clone();
                                let mut bar = apple_seg_bar(p)
                                    .w(seg_width)
                                    .flex_shrink_0()
                                    .child(peer_cap_seg_item(
                                        "默认",
                                        cur.is_none(),
                                        move || {
                                            ui.set_peer_stream_caps(
                                                pid_default.clone(),
                                                PeerStreamCapsPatch::CustomMaxFps(None),
                                            );
                                        },
                                        p,
                                    ));
                                for fps in CUSTOM_MAX_FPS_PRESETS {
                                    let pid_fps = id_caps_fps.clone();
                                    bar = bar.child(peer_cap_seg_item(
                                        fps.to_string(),
                                        cur == Some(fps),
                                        move || {
                                            ui.set_peer_stream_caps(
                                                pid_fps.clone(),
                                                PeerStreamCapsPatch::CustomMaxFps(Some(fps)),
                                            );
                                        },
                                        p,
                                    ));
                                }
                                bar
                            })),
                    )
                    .child(
                        apple_list_row(p, true)
                            .gap(px(10.0))
                            .child(
                                text("最高码率")
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_1)
                                    .flex_shrink_0(),
                            )
                            .child(dynamic(move || {
                                let cur = peer_caps.get().custom_max_bitrate_mbps;
                                let pid_default = id_caps_bitrate.clone();
                                let mut bar = apple_seg_bar(p)
                                    .w(seg_width)
                                    .flex_shrink_0()
                                    .child(peer_cap_seg_item(
                                        "默认",
                                        cur.is_none(),
                                        move || {
                                            ui.set_peer_stream_caps(
                                                pid_default.clone(),
                                                PeerStreamCapsPatch::CustomMaxBitrateMbps(None),
                                            );
                                        },
                                        p,
                                    ));
                                for mbps in CUSTOM_MAX_BITRATE_PRESETS_MBPS {
                                    let pid_mbps = id_caps_bitrate.clone();
                                    bar = bar.child(peer_cap_seg_item(
                                        format!("{mbps}M"),
                                        cur == Some(mbps),
                                        move || {
                                            ui.set_peer_stream_caps(
                                                pid_mbps.clone(),
                                                PeerStreamCapsPatch::CustomMaxBitrateMbps(Some(
                                                    mbps,
                                                )),
                                            );
                                        },
                                        p,
                                    ));
                                }
                                bar
                            })),
                    ),
            )
            .child(
                text("仅对观看此设备生效，高于默认（120fps / 50M）时在浮窗控制条中增加对应档位。")
                    .text_size(px(11.5))
                    .text_color(p.text_3)
                    .px(px(2.0)),
            )
    });

    // 3. Bottom two-row closing card: Inbound Access (X/5 ›) + Governance (›)
    let inbound_summary = computed(move || {
        ui.state.with(|s| {
            inbound_daily_counts(s, &id_inbound_cnt, peer_node_id, is_headless_now)
        })
    });
    let inbound_row_title = format!("允许「{dev_name}」访问本机");
    let inbound_row_a11y = inbound_row_title.clone();

    let bottom_card = apple_group_card(p)
        .child(
            button()
                .accessibility_label(Some(SharedString::from(inbound_row_a11y)))
                .w_full()
                .bg(Color::TRANSPARENT)
                .hover(|s| s.bg(p.bg_subtle))
                .on_press(move || subpage.set(DeviceSheetSubpage::InboundAccess))
                .child(
                    apple_list_row(p, false)
                        .w_full()
                        .child(
                            text(inbound_row_title)
                                .text_size(px(13.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_1)
                                .truncate()
                                .flex_1()
                                .min_w(px(0.0)),
                        )
                        .child(
                            view()
                                .flex_row()
                                .flex_shrink_0()
                                .items_center()
                                .gap(px(4.0))
                                .child(
                                    text(move || {
                                        let (allowed_cnt, total_cnt) = inbound_summary.get();
                                        format!("已允许 {allowed_cnt}/{total_cnt}")
                                    })
                                    .text_size(px(12.5))
                                    .text_color(p.text_2),
                                )
                                .child(text("›").text_size(px(15.0)).text_color(p.text_3)),
                        ),
                ),
        )
        .child(
            button()
                .accessibility_label(Some(SharedString::from("高级权限与成员治理")))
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
                    apple_list_row(p, true)
                        .w_full()
                        .child(
                            text("高级权限与成员治理")
                                .text_size(px(13.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_1)
                                .flex_1()
                                .min_w(px(0.0)),
                        )
                        .child(text("›").text_size(px(15.0)).text_color(p.text_3)),
                ),
        );

    apple_sheet(format!("{dev_name} · 单机选项"), 480.0, None, close, p)
        .child(summary_card)
        .child(remote_desktop_section)
        .child(bottom_card)
        .into_element()
}

fn render_device_inbound_subpage(
    ui: Ui,
    id: String,
    dev_name: String,
    subpage: Signal<DeviceSheetSubpage>,
    p: UiPalette,
) -> AnyElement {
    let close = move || ui.close_overlay();
    let back: Rc<dyn Fn()> = Rc::new(move || subpage.set(DeviceSheetSubpage::Main));
    let peer_node_id = id.parse::<NodeId>().ok();
    let peer_vk = peer_node_id.map(|nid| VerifyingKeyId::from_bytes(*nid.as_bytes()));
    let is_headless_now = ui.state.with_untracked(|s| {
        peer_node_id.is_some_and(|nid| {
            s.host_features
                .as_ref()
                .and_then(|f| f.remote_acl.as_ref())
                .and_then(|acl| {
                    acl.services
                        .iter()
                        .find(|r| r.provider == nid && r.service == AclService::DesktopStream)
                })
                .is_some_and(|row| row.supported == Some(false))
        })
    });

    let id_counts = id.clone();
    let inbound_counts = computed(move || {
        ui.state
            .with(|s| inbound_daily_counts(s, &id_counts, peer_node_id, is_headless_now))
    });

    let id_deny_all = id.clone();
    let name_deny_all = dev_name.clone();
    let id_allow_all = id.clone();
    let name_allow_all = dev_name.clone();
    let batch_bar = view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(
            text(move || {
                let (allowed_cnt, total_cnt) = inbound_counts.get();
                format!("已允许 {allowed_cnt}/{total_cnt} 项本机协作能力")
            })
            .text_size(px(12.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(p.text_2),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(when(
                    move || {
                        let (allowed_cnt, total_cnt) = inbound_counts.get();
                        allowed_cnt < total_cnt
                    },
                    move || {
                        let pid = id_allow_all.clone();
                        let who = name_allow_all.clone();
                        action_button_xs("恢复全部允许", ButtonVariant::Soft, p, move || {
                            dispatch_inbound_daily_batch(
                                ui,
                                &pid,
                                peer_node_id,
                                is_headless_now,
                                true,
                            );
                            ui.show_toast(format!("已恢复允许「{who}」访问本机"));
                        })
                    },
                ))
                .child(when(
                    move || inbound_counts.with(|(allowed_cnt, _)| *allowed_cnt > 0),
                    move || {
                        let pid = id_deny_all.clone();
                        let who = name_deny_all.clone();
                        action_button_xs("全部禁止", ButtonVariant::Danger, p, move || {
                            dispatch_inbound_daily_batch(
                                ui,
                                &pid,
                                peer_node_id,
                                is_headless_now,
                                false,
                            );
                            ui.show_toast(format!("已禁止「{who}」访问本机"));
                        })
                    },
                )),
        );

    let id_stream_chk = id.clone();
    let id_stream_toggle = id.clone();
    let stream_inbound = computed(move || {
        ui.state
            .with(|s| inbound_stream_state(s, &id_stream_chk, peer_node_id))
    });

    let mut inbound_card = apple_group_card(p).child(
        apple_list_row(p, false)
            .child(
                view()
                    .flex_col()
                    .gap(px(2.0))
                    .flex_1()
                    .min_w(px(0.0))
                    .child(
                        text("观看本机屏幕")
                            .text_size(px(13.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_1),
                    )
                    .child(
                        text(move || {
                            let (supported, local_enabled, _) = stream_inbound.get();
                            if !supported {
                                "当前宿主不支持桌面串流"
                            } else if !local_enabled {
                                "本机总开关已关"
                            } else {
                                "允许此设备观看本机画面与音频"
                            }
                        })
                        .text_size(px(11.5))
                        .text_color(p.text_3),
                    ),
            )
            .child(dynamic(move || {
                let (supported, local_enabled, allowed) = stream_inbound.get();
                let pid_fallback = id_stream_toggle.clone();
                #[cfg(any(windows, test, not(feature = "host-runtime")))]
                let missing_target = false;
                #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
                let missing_target = peer_node_id.is_none();
                ios_switch(
                    Some(SharedString::from("允许此设备观看本机屏幕")),
                    move || allowed,
                    missing_target || !supported || !local_enabled,
                    false,
                    move |next| {
                        if let Some(nid) = peer_node_id {
                            ui.send(Action::SetLocalServicePeerRule {
                                service: AclService::DesktopStream,
                                peer: nid,
                                allowed: next,
                            });
                        } else {
                            #[cfg(any(windows, test, not(feature = "host-runtime")))]
                            ui.send(Action::DesktopStream(
                                crate::desktop_stream::Action::Access(pid_fallback.clone(), next),
                            ));
                            #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
                            let _ = &pid_fallback;
                        }
                    },
                    p,
                )
            })),
    );

    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    if !is_headless_now {
        let kvm_check_id = id.clone();
        let kvm_toggle_id = id.clone();
        let kvm_inbound = computed(move || {
            ui.state
                .with(|s| inbound_kvm_state(s, &kvm_check_id, peer_node_id))
        });
        inbound_card = inbound_card.child(
            apple_list_row(p, true)
                .child(
                    view()
                        .flex_col()
                        .gap(px(2.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .child(
                            text("共享键鼠")
                                .text_size(px(13.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_1),
                        )
                        .child(
                            text(move || {
                                let (supported, local_enabled, _) = kvm_inbound.get();
                                if !supported {
                                    "当前宿主不支持共享键鼠"
                                } else if !local_enabled {
                                    "本机总开关已关"
                                } else {
                                    "允许这台电脑与本机跨屏共享鼠标与键盘"
                                }
                            })
                            .text_size(px(11.5))
                            .text_color(p.text_3),
                        ),
                )
                .child(dynamic(move || {
                    let (supported, local_enabled, allowed) = kvm_inbound.get();
                    let peer_for_toggle = kvm_toggle_id.clone();
                    ios_switch(
                        Some(SharedString::from("单机共享键鼠")),
                        move || allowed,
                        !supported || !local_enabled,
                        false,
                        move |next| {
                            let has_local_acl = ui.state.with_untracked(|s| {
                                s.host_features
                                    .as_ref()
                                    .and_then(|f| f.local_acl.as_ref())
                                    .is_some()
                            });
                            if let Some(nid) = peer_node_id {
                                ui.send(Action::SetLocalServicePeerRule {
                                    service: AclService::DesktopInput,
                                    peer: nid,
                                    allowed: next,
                                });
                            }
                            if !has_local_acl || peer_node_id.is_none() {
                                ui.send(Action::DesktopInput(
                                    crate::desktop_input::Action::Permit {
                                        peer: peer_for_toggle.clone(),
                                        allowed: next,
                                    },
                                ));
                            }
                        },
                        p,
                    )
                })),
        );
    }

    // Universal Clipboard per-peer switch
    {
        let clip_toggle_id = id.clone();
        let clip_inbound = computed(move || ui.state.with(|s| inbound_clip_state(s, peer_node_id)));
        inbound_card = inbound_card.child(
            apple_list_row(p, true)
                .child(
                    view()
                        .flex_col()
                        .gap(px(2.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .child(
                            text("通用剪贴板")
                                .text_size(px(13.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_1),
                        )
                        .child(
                            text(move || {
                                let (supported, local_enabled, _) = clip_inbound.get();
                                if !supported {
                                    "当前宿主不支持通用剪贴板"
                                } else if !local_enabled {
                                    "本机总开关已关"
                                } else {
                                    "与这台设备双向互通复制内容"
                                }
                            })
                            .text_size(px(11.5))
                            .text_color(p.text_3),
                        ),
                )
                .child(dynamic(move || {
                    let (supported, local_enabled, allowed) = clip_inbound.get();
                    let peer_for_toggle = clip_toggle_id.clone();
                    ios_switch(
                        Some(SharedString::from("单机通用剪贴板")),
                        move || allowed,
                        !supported || !local_enabled,
                        true,
                        move |next| {
                            ui.send(Action::ClipboardAccess(peer_for_toggle.clone(), next));
                        },
                        p,
                    )
                })),
        );
    }

    // Per-device file receive ACL
    #[cfg(any(
        windows,
        target_os = "android",
        test,
        not(feature = "host-runtime")
    ))]
    {
        let files_check_id = id.clone();
        let files_inbound = computed(move || {
            ui.state
                .with(|s| inbound_files_state(s, &files_check_id, peer_node_id))
        });
        inbound_card = inbound_card.child(
            apple_list_row(p, true)
                .child(
                    view()
                        .flex_col()
                        .gap(px(2.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .child(
                            text("允许接收此设备的文件")
                                .text_size(px(13.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_1),
                        )
                        .child(
                            text(move || {
                                let (supported, local_enabled, _) = files_inbound.get();
                                if !supported {
                                    "当前设备不支持文件接收"
                                } else if !local_enabled {
                                    "本机总开关已关"
                                } else {
                                    "关闭后将拒绝来自这台设备的文件发送请求"
                                }
                            })
                            .text_size(px(11.5))
                            .text_color(p.text_3),
                        ),
                )
                .child(dynamic(move || {
                    let (supported, local_enabled, allowed) = files_inbound.get();
                    ios_switch(
                        Some(SharedString::from("允许接收此设备的文件")),
                        move || allowed,
                        peer_node_id.is_none() || !supported || !local_enabled,
                        false,
                        move |next| {
                            if let Some(peer) = peer_node_id {
                                ui.send(Action::SetLocalServicePeerRule {
                                    service: AclService::Files,
                                    peer,
                                    allowed: next,
                                });
                            }
                        },
                        p,
                    )
                })),
        );
    }

    // Cross-device Notifications per-peer subtractive switch
    {
        let notif_inbound = computed(move || ui.state.with(|s| inbound_notif_state(s, peer_node_id)));
        inbound_card = inbound_card.child(
            apple_list_row(p, true)
                .child(
                    view()
                        .flex_col()
                        .gap(px(2.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .child(
                            text("通知同步")
                                .text_size(px(13.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_1),
                        )
                        .child(
                            text(move || {
                                let (local_enabled, _) = notif_inbound.get();
                                if !local_enabled {
                                    "本机总开关已关"
                                } else {
                                    "允许与这台设备同步跨设备通知"
                                }
                            })
                            .text_size(px(11.5))
                            .text_color(p.text_3),
                        ),
                )
                .child(dynamic(move || {
                    let (local_enabled, allowed) = notif_inbound.get();
                    ios_switch(
                        Some(SharedString::from("单机通知同步")),
                        move || allowed,
                        peer_node_id.is_none() || !local_enabled,
                        false,
                        move |next| {
                            if let Some(nid) = peer_node_id {
                                ui.send(Action::SetLocalServicePeerRule {
                                    service: AclService::Notifications,
                                    peer: nid,
                                    allowed: next,
                                });
                            }
                        },
                        p,
                    )
                })),
        );
    }

    // Aggregated navigation row -> LocalDevAndMesh subpage (only shown when Dev or Mesh lens is enabled)
    let dev_mesh_summary = computed(move || {
        let dev_on = ui.dev_lens_enabled.get();
        let mesh_on = ui.mesh_lens_enabled.get();
        if !dev_on && !mesh_on {
            return (false, false, 0usize, false, None::<usize>);
        }
        ui.state.with(|s| {
            let dev_services = [
                AclService::Terminal,
                AclService::TcpForward,
                AclService::UdpForward,
                AclService::Web,
            ];
            let dev_allowed = if dev_on {
                peer_node_id
                    .map(|nid| {
                        s.host_features
                            .as_ref()
                            .and_then(|f| f.local_acl.as_ref())
                            .map(|acl| {
                                dev_services
                                    .iter()
                                    .filter(|svc| {
                                        acl.services
                                            .iter()
                                            .find(|r| r.service == **svc)
                                            .is_some_and(|r| {
                                                crate::settings_sheet_v4::acl_peer_allowed(
                                                    r.members_default_allow,
                                                    &r.peer_rules,
                                                    &nid,
                                                )
                                            })
                                    })
                                    .count()
                            })
                            .unwrap_or(0)
                    })
                    .unwrap_or(0)
            } else {
                0
            };
            let vn_enabled = mesh_on && s.virtual_network.as_ref().is_some_and(|vn| vn.enabled);
            let vip_rules = if mesh_on {
                let local_vk = local_verifying_key(s);
                let local_acl = s
                    .acl_view()
                    .rules()
                    .filter(|acl| Some(acl.provider) == local_vk);
                match (local_acl, peer_vk) {
                    (Some(acl), Some(pvk)) => Some(
                        acl.virtual_ip_rules
                            .iter()
                            .filter(|r| {
                                r.peer == pvk && r.effect == VirtualNetworkRuleEffect::Allow
                            })
                            .count(),
                    ),
                    _ => None,
                }
            } else {
                None
            };
            (dev_on, mesh_on, dev_allowed, vn_enabled, vip_rules)
        })
    });

    inbound_card = inbound_card.child(when(
        move || ui.dev_lens_enabled.get() || ui.mesh_lens_enabled.get(),
        move || {
            button()
                .accessibility_label(move || {
                    Some(SharedString::from(
                        match (ui.dev_lens_enabled.get(), ui.mesh_lens_enabled.get()) {
                            (true, true) => "开发服务与私网 IP 访问",
                            (true, false) => "远程开发访问",
                            (false, true) => "私网 IP 访问",
                            (false, false) => "进阶访问",
                        },
                    ))
                })
                .w_full()
                .bg(Color::TRANSPARENT)
                .hover(|s| s.bg(p.bg_subtle))
                .on_press(move || subpage.set(DeviceSheetSubpage::LocalDevAndMesh))
                .child(
                    apple_list_row(p, true)
                        .w_full()
                        .child(
                            view()
                                .flex_col()
                                .items_start()
                                .gap(px(2.0))
                                .flex_1()
                                .min_w(px(0.0))
                                .child(
                                    text(move || {
                                        match (ui.dev_lens_enabled.get(), ui.mesh_lens_enabled.get()) {
                                            (true, true) => "开发服务与私网 IP 访问",
                                            (true, false) => "远程开发访问",
                                            (false, true) => "私网 IP 访问",
                                            (false, false) => "",
                                        }
                                    })
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_1),
                                )
                                .child(
                                    text(move || {
                                        let (dev_on, mesh_on, dev_allowed, vn_enabled, vip_rules) =
                                            dev_mesh_summary.get();
                                        let mut parts = Vec::new();
                                        if dev_on {
                                            parts.push(format!("已放行 {dev_allowed} 项开发服务"));
                                        }
                                        if mesh_on {
                                            if !vn_enabled {
                                                parts.push("本机虚拟私网未启用".to_owned());
                                            } else if let Some(vip_cnt) = vip_rules {
                                                parts.push(format!("VIP {vip_cnt} 条规则"));
                                            } else {
                                                parts.push("私网规则同步中".to_owned());
                                            }
                                        }
                                        parts.join(" · ")
                                    })
                                    .text_size(px(11.5))
                                    .text_color(p.text_3),
                                ),
                        )
                        .child(text("›").text_size(px(15.0)).text_color(p.text_3)),
                )
        },
    ));

    apple_sheet(
        format!("允许「{dev_name}」访问本机"),
        480.0,
        Some(("返回".to_owned(), back)),
        close,
        p,
    )
    .child(batch_bar)
    .child(inbound_card)
    .child(ui.notification_device(&id, p))
    .into_element()
}

fn render_device_local_dev_mesh_subpage(
    ui: Ui,
    id: String,
    dev_name: String,
    subpage: Signal<DeviceSheetSubpage>,
    p: UiPalette,
) -> AnyElement {
    dynamic(move || {
        let show_dev = ui.dev_lens_enabled.get();
        let show_mesh = ui.mesh_lens_enabled.get();
        let close = move || ui.close_overlay();
        let back: Rc<dyn Fn()> = Rc::new(move || subpage.set(DeviceSheetSubpage::InboundAccess));

        let peer_node_id = id.parse::<NodeId>().ok();
        let peer_vk = peer_node_id.map(|nid| VerifyingKeyId::from_bytes(*nid.as_bytes()));

        let sheet_title = match (show_dev, show_mesh) {
            (true, true) => "开发服务与私网 IP 访问",
            (true, false) => "远程开发访问",
            (false, true) => "私网 IP 访问",
            (false, false) => "进阶访问",
        };

        let mut sheet = apple_sheet(
            sheet_title,
            480.0,
            Some((dev_name.clone(), back)),
            close,
            p,
        );

        if show_dev {
            let dev_items: [(AclService, &'static str, &'static str); 4] = [
                (AclService::Terminal, "远程终端", "允许此设备打开本机命令行"),
                (
                    AclService::TcpForward,
                    "TCP 端口转发",
                    "允许此设备访问本机白名单开放的 TCP 端口",
                ),
                (
                    AclService::UdpForward,
                    "UDP 端口转发",
                    "允许此设备访问本机白名单开放的 UDP 端口",
                ),
                (AclService::Web, "内网网页代理", "允许此设备访问本机开放的网页服务"),
            ];

            let mut dev_card = apple_group_card(p);
            for (idx, (service, label, desc)) in dev_items.into_iter().enumerate() {
                let svc_state = computed(move || {
                    ui.state.with(|s| {
                        let row = s
                            .host_features
                            .as_ref()
                            .and_then(|f| f.local_acl.as_ref())
                            .and_then(|acl| acl.services.iter().find(|r| r.service == service));
                        let supported = row.map(|r| r.supported).unwrap_or(true);
                        let master_on = row.map(|r| r.enabled).unwrap_or(false);
                        let allowed = peer_node_id.is_some_and(|nid| {
                            row.is_some_and(|r| {
                                crate::settings_sheet_v4::acl_peer_allowed(
                                    r.members_default_allow,
                                    &r.peer_rules,
                                    &nid,
                                )
                            })
                        });
                        (supported, master_on, allowed)
                    })
                });
                dev_card = dev_card.child(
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
                                        let (supported, master_on, _) = svc_state.get();
                                        if !supported {
                                            "当前宿主不支持此服务".to_owned()
                                        } else if !master_on {
                                            format!(
                                                "{desc}（本机总开关当前关闭，开启总开关后对此设备生效）"
                                            )
                                        } else {
                                            desc.to_owned()
                                        }
                                    })
                                    .text_size(px(11.5))
                                    .text_color(p.text_3),
                                ),
                        )
                        .child(dynamic(move || {
                            let (supported, _, allowed) = svc_state.get();
                            ios_switch(
                                Some(SharedString::from(format!("允许使用本机{label}"))),
                                move || allowed,
                                peer_node_id.is_none() || !supported,
                                false,
                                move |next| {
                                    if let Some(nid) = peer_node_id {
                                        ui.send(Action::SetLocalServicePeerRule {
                                            service,
                                            peer: nid,
                                            allowed: next,
                                        });
                                    }
                                },
                                p,
                            )
                        })),
                );
            }
            sheet = sheet.child(
                view()
                    .flex_col()
                    .gap(px(6.0))
                    .child(section_label(
                        format!("允许「{dev_name}」使用的本机开发服务"),
                        p,
                    ))
                    .child(dev_card),
            );
        }

        if show_mesh {
            let vn_state = computed(move || {
                ui.state.with(|s| {
                    let local_vk = local_verifying_key(s);
                    let Some(vn) = s.virtual_network.as_ref() else {
                        return (
                            false,
                            false,
                            false,
                            false,
                            None::<String>,
                            None::<Vec<VirtualIpRuleDto>>,
                        );
                    };
                    let rules = s
                        .acl_view()
                        .rules()
                        .filter(|acl| Some(acl.provider) == local_vk)
                        .map(|acl| acl.virtual_ip_rules.clone());
                    let vip = vn.local_ipv4.clone().or_else(|| vn.local_ipv6.clone());
                    (true, vn.supported, vn.enabled, vn.can_manage_local, vip, rules)
                })
            });
            let can_save_local_vn =
                computed(move || ui.state.with(|s| s.acl_view().can_save(None).is_ok()));

            let icmp_sel = VirtualNetworkSelectorDto {
                proto: Some(VirtualNetworkProto::Icmp),
                port_start: None,
                port_end: None,
            };
            let ssh_sel = VirtualNetworkSelectorDto {
                proto: Some(VirtualNetworkProto::Tcp),
                port_start: Some(22),
                port_end: Some(22),
            };
            let all_sel = VirtualNetworkSelectorDto {
                proto: None,
                port_start: None,
                port_end: None,
            };

            let vip_toggles: [(&'static str, &'static str, VirtualNetworkSelectorDto); 3] = [
                ("允许 Ping 本机 (ICMP)", "放行来自此设备的 ICMP 探测", icmp_sel),
                (
                    "允许 SSH 连入本机 (TCP :22)",
                    "放行此设备通过本机私网 IP 访问 22 端口",
                    ssh_sel,
                ),
                (
                    "允许访问本机全部私网端口",
                    "放行此设备访问本机虚拟 IP 的全协议与端口",
                    all_sel,
                ),
            ];

            let mut mesh_card = apple_group_card(p).child(
                apple_list_row(p, false)
                    .child(
                        view()
                            .flex_col()
                            .gap(px(2.0))
                            .flex_1()
                            .min_w(px(0.0))
                            .child(
                                text("本机虚拟私网状态")
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_1),
                            )
                            .child(
                                text(move || {
                                    vn_state.with(|(loaded, supported, enabled, _, vip, rules)| {
                                        if !*loaded {
                                            "等待宿主同步虚拟私网状态…".to_owned()
                                        } else if !*supported {
                                            "当前宿主不支持虚拟私网".to_owned()
                                        } else if !*enabled {
                                            "本机尚未启用虚拟私网（开启后可按设备放行私网 IP 端口）"
                                                .to_owned()
                                        } else if rules.is_none() {
                                            "正在加载本机私网入站规则…".to_owned()
                                        } else if let Some(addr) = vip {
                                            format!("本机 VIP：{addr}")
                                        } else {
                                            "已启用 · 正在分配本机虚拟 IP".to_owned()
                                        }
                                    })
                                })
                                .text_size(px(11.5))
                                .text_color(p.text_3),
                            ),
                    )
                    .child(dynamic(move || {
                        let (loaded, supported, enabled, can_manage_local, _, _) = vn_state.get();
                        ios_switch(
                            Some(SharedString::from("本机虚拟私网总开关")),
                            move || enabled,
                            !loaded || !supported || !can_manage_local,
                            true,
                            move |next| ui.send(Action::SetVirtualNetworkEnabled(next)),
                            p,
                        )
                    })),
            );

            for (label, desc, selector) in vip_toggles {
                let sel_check = selector.clone();
                let sel_send = selector;
                mesh_card = mesh_card.child(when(
                    move || vn_state.with(|t| t.2),
                    move || {
                        let sel_check = sel_check.clone();
                        let sel_send = sel_send.clone();
                        apple_list_row(p, true)
                            .child(row_title_desc(label, desc, p))
                            .child(dynamic(move || {
                                let allowed = peer_vk.is_some_and(|pvk| {
                                    vn_state.with(|t| {
                                        t.5.as_deref().is_some_and(|rules| {
                                            has_vip_allow_rule(rules, pvk, &sel_check)
                                        })
                                    })
                                });
                                let disabled = peer_vk.is_none() || !can_save_local_vn.get();
                                let sel_go = sel_send.clone();
                                ios_switch(
                                    Some(SharedString::from(label)),
                                    move || allowed,
                                    disabled,
                                    false,
                                    move |next| {
                                        if let Some(pvk) = peer_vk {
                                            ui.send(Action::SetVirtualIpRule {
                                                provider: None,
                                                peers: vec![pvk],
                                                selector: sel_go.clone(),
                                                effect: next
                                                    .then_some(VirtualNetworkRuleEffect::Allow),
                                            });
                                        }
                                    },
                                    p,
                                )
                            }))
                    },
                ));
            }

            mesh_card = mesh_card.child(
                button()
                    .w_full()
                    .bg(Color::TRANSPARENT)
                    .hover(|s| s.bg(p.bg_subtle))
                    .on_press(move || ui.jump_to_mesh_rules(None))
                    .child(
                        apple_list_row(p, true)
                            .w_full()
                            .child(row_title_desc(
                                "前往私网细化自定义端口",
                                "打开「私网」并自动展开本机访问规则抽屉",
                                p,
                            ))
                            .child(text("›").text_size(px(15.0)).text_color(p.text_3)),
                    ),
            );

            sheet = sheet.child(
                view()
                    .flex_col()
                    .gap(px(6.0))
                    .child(section_label(
                        format!("允许「{dev_name}」通过虚拟私网 IP 访问本机"),
                        p,
                    ))
                    .child(mesh_card),
            );
        }

        if !show_dev && !show_mesh {
            sheet = sheet.child(inline_note(
                "远程开发与虚拟私网当前均已关闭，可在「设置 → 进阶能力与调试」中按需开启。",
                Tone::Neutral,
                p,
            ));
        }

        sheet.into_element()
    })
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
        if ui.skin() == PlatformSkin::FluentWin11 {
            ui.close_overlay();
            ui.open_device_options(id_back.clone(), false);
        } else {
            ui.overlay.set(Some(Overlay::DeviceSheet {
                id: id_back.clone(),
                governance: false,
            }));
        }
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

    // 2. Delegated Remote Provider Service Policies (All 9 services + target selector + cold-start unlock)
    let provider_id = id.parse::<NodeId>().ok();
    let target_mode = signal(RemoteTargetMode::LocalHost);
    let selected_peer_y = signal(Option::<NodeId>::None);

    let id_members = id.clone();
    let non_provider_members = computed(move || {
        ui.state.with(|s| {
            s.devices
                .iter()
                .filter(|d| d.id != id_members)
                .filter_map(|d| Some((d.id.parse::<NodeId>().ok()?, d.own, device_label(d))))
                .collect::<Vec<_>>()
        })
    });
    let other_members = computed(move || {
        non_provider_members.with(|members| {
            members
                .iter()
                .filter(|(_, is_own, _)| !*is_own)
                .map(|(nid, _, label)| (*nid, label.clone()))
                .collect::<Vec<_>>()
        })
    });
    let active_target = computed(move || match target_mode.get() {
        RemoteTargetMode::LocalHost => Some(RemotePolicyTarget::LocalHost),
        RemoteTargetMode::AllMembers => Some(RemotePolicyTarget::AllMembers),
        RemoteTargetMode::SpecificPeer => {
            let others = other_members.get();
            let chosen = selected_peer_y.get();
            chosen
                .filter(|cid| others.iter().any(|(nid, _)| nid == cid))
                .or_else(|| others.first().map(|(nid, _)| *nid))
                .map(RemotePolicyTarget::Peer)
        }
    });

    let target_selector_bar = dynamic(move || {
        let mode = target_mode.get();
        let others = other_members.get();
        let has_others = !others.is_empty();
        let current_peer = active_target.get().and_then(|t| match t {
            RemotePolicyTarget::Peer(nid) => Some(nid),
            _ => None,
        });
        let first_other = others.first().map(|(nid, _)| *nid);

        let mut seg = skin_seg_bar(ui.skin(), p)
            .child(skin_seg_item(
                ui.skin(),
                "本机",
                mode == RemoteTargetMode::LocalHost,
                move || target_mode.set(RemoteTargetMode::LocalHost),
                p,
            ))
            .child(skin_seg_item(
                ui.skin(),
                "全部其他成员",
                mode == RemoteTargetMode::AllMembers,
                move || target_mode.set(RemoteTargetMode::AllMembers),
                p,
            ));
        if has_others {
            seg = seg.child(skin_seg_item(
                ui.skin(),
                "指定设备…",
                mode == RemoteTargetMode::SpecificPeer,
                move || {
                    if selected_peer_y.get_untracked().is_none() {
                        selected_peer_y.set(first_other);
                    }
                    target_mode.set(RemoteTargetMode::SpecificPeer);
                },
                p,
            ));
        }

        let peer_pills = (mode == RemoteTargetMode::SpecificPeer).then(|| {
            if others.is_empty() {
                text("当前网络暂无其他成员设备可选。")
                    .text_size(px(11.5))
                    .text_color(p.text_3)
                    .into_element()
            } else {
                others
                    .into_iter()
                    .fold(
                        view().flex_row().flex_wrap().items_center().gap(px(6.0)),
                        |row, (peer_nid, peer_name)| {
                            let active = current_peer == Some(peer_nid);
                            row.child(
                                button()
                                    .accessibility_label(Some(SharedString::from(format!(
                                        "选择被授权设备 {peer_name}"
                                    ))))
                                    .px(px(10.0))
                                    .py(px(4.0))
                                    .rounded_full()
                                    .border_1()
                                    .border_color(if active {
                                        p.accent_border
                                    } else {
                                        p.border
                                    })
                                    .bg(if active {
                                        p.accent_soft
                                    } else {
                                        p.bg_subtle
                                    })
                                    .on_press(move || selected_peer_y.set(Some(peer_nid)))
                                    .child(
                                        text(if active {
                                            format!("✓ {peer_name}")
                                        } else {
                                            peer_name
                                        })
                                        .text_size(px(12.0))
                                        .font_weight(if active {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            FontWeight::NORMAL
                                        })
                                        .text_color(if active { p.accent } else { p.text_2 }),
                                    ),
                            )
                        },
                    )
                    .into_element()
            }
        });

        view()
            .flex_col()
            .gap(px(6.0))
            .child(seg)
            .child(peer_pills)
    });

    let policy_items: [(AclService, &'static str); 9] = [
        (AclService::DesktopStream, "桌面被观看"),
        (AclService::DesktopInput, "共享键鼠"),
        (AclService::Clipboard, "通用剪贴板"),
        (AclService::Files, "接收文件"),
        (AclService::Notifications, "通知同步"),
        (AclService::Terminal, "远程终端"),
        (AclService::TcpForward, "TCP 端口转发"),
        (AclService::UdpForward, "UDP 端口转发"),
        (AclService::Web, "内网网页代理"),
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
                                let target_opt = active_target.get();
                                let members = non_provider_members.get();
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
                                        None => {
                                            "尚未签发账本规则（拨动开关将直接写入初始规则）"
                                                .to_owned()
                                        }
                                        Some(r) if r.supported == Some(false) => {
                                            "对方平台不支持".to_owned()
                                        }
                                        Some(r) => {
                                            let auth_text = match target_opt {
                                                Some(RemotePolicyTarget::LocalHost) => {
                                                    if r.allowed {
                                                        "已授权本机".to_owned()
                                                    } else {
                                                        "未授权本机".to_owned()
                                                    }
                                                }
                                                Some(RemotePolicyTarget::AllMembers) => {
                                                    let total = members.len();
                                                    let allowed_cnt = members
                                                        .iter()
                                                        .filter(|(m, is_own, _)| {
                                                            if *is_own {
                                                                r.allowed
                                                            } else {
                                                                crate::settings_sheet_v4::acl_peer_allowed(
                                                                    r.members_default_allow,
                                                                    &r.peer_rules,
                                                                    m,
                                                                )
                                                            }
                                                        })
                                                        .count();
                                                    if total == 0 {
                                                        "暂无其他成员".to_owned()
                                                    } else if allowed_cnt == total {
                                                        "已授权全部其他成员".to_owned()
                                                    } else if allowed_cnt == 0 {
                                                        "未授权其他成员".to_owned()
                                                    } else {
                                                        format!(
                                                            "已授权 {allowed_cnt} / {total} 台成员"
                                                        )
                                                    }
                                                }
                                                Some(RemotePolicyTarget::Peer(y)) => {
                                                    let y_name = members
                                                        .iter()
                                                        .find(|(m, _, _)| *m == y)
                                                        .map(|(_, _, n)| n.as_str())
                                                        .unwrap_or("该设备");
                                                    if crate::settings_sheet_v4::acl_peer_allowed(
                                                        r.members_default_allow,
                                                        &r.peer_rules,
                                                        &y,
                                                    ) {
                                                        format!("已授权 {y_name}")
                                                    } else if r.members_default_allow
                                                        && r.peer_rules.get(&y) == Some(&false)
                                                    {
                                                        format!("已单独禁止 {y_name}")
                                                    } else {
                                                        format!("未授权 {y_name}")
                                                    }
                                                }
                                                None => "请先选择授权目标".to_owned(),
                                            };
                                            let host_suffix = match r.enabled {
                                                Some(true) => " · 对方本地已开启",
                                                Some(false) => " · 对方本地总开关关闭",
                                                None => " · 等待对方在线宣告状态",
                                            };
                                            format!("{auth_text}{host_suffix}")
                                        }
                                    }
                                })
                            })
                            .text_size(px(11.5))
                            .text_color(p.text_3),
                        ),
                )
                .child(dynamic(move || {
                    let (_, can_manage, _) = gov_state.get();
                    let target_opt = active_target.get();
                    let members = non_provider_members.get();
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
                    let allowed = match target_opt {
                        Some(RemotePolicyTarget::LocalHost) => {
                            row.as_ref().is_some_and(|r| r.allowed)
                        }
                        Some(RemotePolicyTarget::Peer(y)) => row.as_ref().is_some_and(|r| {
                            crate::settings_sheet_v4::acl_peer_allowed(
                                r.members_default_allow,
                                &r.peer_rules,
                                &y,
                            )
                        }),
                        Some(RemotePolicyTarget::AllMembers) => {
                            !members.is_empty()
                                && row.as_ref().is_some_and(|r| {
                                    members.iter().all(|(m, is_own, _)| {
                                        if *is_own {
                                            r.allowed
                                        } else {
                                            crate::settings_sheet_v4::acl_peer_allowed(
                                                r.members_default_allow,
                                                &r.peer_rules,
                                                m,
                                            )
                                        }
                                    })
                                })
                        }
                        None => false,
                    };
                    let disabled = !can_manage
                        || target_opt.is_none()
                        || (matches!(target_opt, Some(RemotePolicyTarget::AllMembers))
                            && members.is_empty())
                        || row.as_ref().is_some_and(|r| r.supported == Some(false));
                    let rev = row.as_ref().and_then(|r| r.saved_revision);
                    ios_switch(
                        Some(SharedString::from(format!("远端策略 {label}"))),
                        move || allowed,
                        disabled,
                        false,
                        move |next| {
                            if let (Some(pid), Some(target)) = (provider_id, target_opt) {
                                ui.send(Action::SetRemoteProviderPolicy {
                                    provider: pid,
                                    service,
                                    target,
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

    // 2b. Jump directly to delegated virtual network firewall rules for this provider
    let mesh_acl_card = apple_group_card(p).child(
        button()
            .w_full()
            .bg(Color::TRANSPARENT)
            .hover(|s| s.bg(p.bg_subtle))
            .disabled(provider_id.is_none())
            .on_press(move || {
                if let Some(pid) = provider_id {
                    let vk_id = VerifyingKeyId::from_bytes(*pid.as_bytes());
                    ui.jump_to_mesh_rules(Some(vk_id));
                }
            })
            .child(
                apple_list_row(p, false)
                    .w_full()
                    .child(row_title_desc(
                        format!("代管「{dev_name}」的私网防火墙规则"),
                        "配置谁能通过虚拟 IP 或子网路由访问该设备",
                        p,
                    ))
                    .child(text("›").text_size(px(15.0)).text_color(p.text_3)),
            ),
    );

    // 3. Link diagnostics & throughput jump -> Overlay::Diag focused on this peer
    let id_diag = id.clone();
    let diag_card = apple_group_card(p).child(
        button()
            .w_full()
            .bg(Color::TRANSPARENT)
            .hover(|s| s.bg(p.bg_subtle))
            .on_press(move || ui.open_diag(Some(id_diag.clone())))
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
            .gap(px(8.0))
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(section_label(
                        format!("代管「{dev_name}」的访问授权策略（管理员）"),
                        p,
                    ))
                    .child(action_button_sm("刷新", ButtonVariant::Ghost, p, move || {
                        ui.send(Action::QueryRemoteProviderPolicies);
                    })),
            )
            .child(inline_note(
                format!(
                    "宿主机本地总开关由该设备自己掌控；管理员在此签发谁被允许访问「{dev_name}」的签名账本规则。"
                ),
                Tone::Blue,
                p,
            ))
            .child(target_selector_bar)
            .child(policies_card)
            .child(
                text("修改后会写入已签名策略账本；若对端当前离线，下次上线自动生效。")
                    .text_size(px(11.5))
                    .text_color(p.text_3),
            ),
    )
    .child(mesh_acl_card)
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
            let launch_pick = move |folders: bool| {
                let Some(target) = selected_peer.get_untracked() else {
                    ui.show_toast("请先选择一台接收设备".into());
                    return;
                };
                let prev_sel = ui.state.with_untracked(|s| s.files.selection_id());
                ui.owner.run(move || {
                    spawn(async move {
                        let outcome = if folders {
                            FileDialog::new().open_folders().await
                        } else {
                            FileDialog::new().open_files().await
                        };
                        match outcome {
                            Ok(paths) if !paths.is_empty() => {
                                pending_submit.set(Some((target, prev_sel)));
                                ui.send(Action::Files(crate::shares::Action::Select(paths)));
                            }
                            Ok(_) => {}
                            Err(err) => {
                                ui.message.set(format!(
                                    "无法打开文件选择窗口：{}",
                                    crate::sanitize_diagnostic_text(&err)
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
                            launch_pick(false);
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
                            launch_pick(true);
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
                    action_button_sm(
                        if ui.skin() == PlatformSkin::Material3Android {
                            "查看全部传输记录"
                        } else {
                            "查看全部传输记录 ›"
                        },
                        ButtonVariant::Ghost,
                        p,
                        move || {
                            let target = selected_peer.get_untracked();
                            ui.open_files(target);
                        },
                    )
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
                    action_button_sm(
                        "查看传输记录",
                        ButtonVariant::Ghost,
                        p,
                        move || {
                            ui.open_files(selected_peer.get_untracked());
                        },
                    )
                    .min_h(px(48.0))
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
            let launch_pick = move |folders: bool| {
                let target = selected_peer.get_untracked();
                ui.owner.run(move || {
                    spawn(async move {
                        let outcome = if folders {
                            FileDialog::new().open_folders().await
                        } else {
                            FileDialog::new().open_files().await
                        };
                        match outcome {
                            Ok(paths) if !paths.is_empty() => {
                                ui.send(Action::Files(crate::shares::Action::Select(paths)));
                                ui.open_files(target);
                            }
                            Ok(_) => {}
                            Err(err) => {
                                ui.message.set(format!(
                                    "无法打开文件选择窗口：{}",
                                    crate::sanitize_diagnostic_text(&err)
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
                            launch_pick(false);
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
                            launch_pick(true);
                        })
                        .child(
                            text("选择文件夹发送…")
                                .text_size(px(13.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_1),
                        ),
                )
                .child(
                    action_button_sm(
                        if ui.skin() == PlatformSkin::Material3Android {
                            "查看全部传输记录"
                        } else {
                            "查看全部传输记录 ›"
                        },
                        ButtonVariant::Ghost,
                        p,
                        move || {
                            ui.open_files(selected_peer.get_untracked());
                        },
                    )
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
            skin_group_card(ui.skin(), 0, 1, p)
                .child(apple_list_row(p, false).child(row_title_desc(
                    "当前宿主暂未启用图形文件发送",
                    "请通过 Windows 或 Android 客户端，或使用 miocube 命令行发起文件传输。",
                    p,
                )))
                .into_element()
        }
    };

    let modal_body = view()
        .flex_col()
        .gap(px(12.0))
        .child(peer_selector)
        .child(body)
        .into_element();
    skin_daily_modal(ui, sheet_title, 480.0, close, modal_body, p)
}

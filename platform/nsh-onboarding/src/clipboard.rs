#[cfg(any(test, feature = "host-runtime"))]
use crate::diagnostics;
use crate::{
    Ui,
    diagnostics::{DiagnosticError, ServiceDiagnostic, ServiceSlot, sanitize_diagnostic_text},
    node::Action,
    peer_label,
    ui_icons::{UiIcon, icon_view},
    ui_kit::{self, ButtonVariant, Tone, UiPalette, badge, inline_note},
};
use miocube_types::clipboard::{ClipboardStatus, Format};
use nsh_core::prelude::*;

#[derive(Clone, PartialEq)]
pub struct Panel {
    status: ClipboardStatus,
    peers: Vec<(String, bool)>,
    last_error: Option<DiagnosticError>,
}

fn format_label(format: Format) -> &'static str {
    match format {
        Format::PlainUtf8 => "纯文本",
        Format::HtmlFragment => "HTML 片段",
        Format::ImagePng => "PNG 图片",
        Format::FileSelection => "文件选区",
    }
}

fn format_list(formats: &[Format]) -> String {
    if formats.is_empty() {
        return "无".into();
    }
    formats
        .iter()
        .map(|format| format_label(*format))
        .collect::<Vec<_>>()
        .join(" · ")
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if (bytes as f64) < MIB {
        format!("{:.1} KiB", bytes as f64 / KIB)
    } else if (bytes as f64) < GIB {
        format!("{:.1} MiB", bytes as f64 / MIB)
    } else {
        format!("{:.2} GiB", bytes as f64 / GIB)
    }
}

pub(crate) fn format_paste_rate(bytes_per_sec: u64) -> String {
    const KB: f64 = 1_000.0;
    const MB: f64 = 1_000_000.0;
    const GB: f64 = 1_000_000_000.0;
    if bytes_per_sec == 0 {
        "0 B/s".into()
    } else if bytes_per_sec < 1_000 {
        format!("{bytes_per_sec} B/s")
    } else if (bytes_per_sec as f64) < MB {
        format!("{:.1} KB/s", bytes_per_sec as f64 / KB)
    } else if (bytes_per_sec as f64) < GB {
        format!("{:.2} MB/s", bytes_per_sec as f64 / MB)
    } else {
        format!("{:.2} GB/s", bytes_per_sec as f64 / GB)
    }
}

impl Panel {
    fn clipboard_available(&self) -> bool {
        self.status.capability.read && self.status.capability.write
    }

    fn unavailable_label(&self) -> &'static str {
        if self.status.capability.backend == "windows-service-companion" {
            "交互会话剪贴板不可用"
        } else {
            "当前系统无法接力剪贴板"
        }
    }

    pub(crate) fn enabled(&self) -> bool {
        self.status.enabled
    }

    pub(crate) fn allowed_count(&self) -> usize {
        self.peers.iter().filter(|(_, allowed)| *allowed).count()
    }

    fn peer_allowed(&self, peer: &str) -> bool {
        self.peers
            .iter()
            .any(|(id, allowed)| id == peer && *allowed)
    }

    #[cfg(any(test, feature = "host-runtime"))]
    pub(crate) fn sync_error_from(&mut self, previous: Option<&Self>) {
        self.last_error = diagnostics::sync_error(
            previous
                .filter(|panel| panel.status.failed == self.status.failed)
                .and_then(|panel| panel.last_error.as_ref()),
            self.status.last_error.clone(),
        );
    }

    fn current_formats(&self) -> String {
        if self.status.enabled && self.clipboard_available() {
            format_list(&self.status.current_formats)
        } else {
            "无".into()
        }
    }

    pub(crate) fn overview(&self, debug: bool) -> String {
        if debug {
            self.diagnostic().slot.status
        } else if !self.clipboard_available() {
            self.unavailable_label().into()
        } else if self.status.enabled {
            "已开启".into()
        } else {
            "已关闭".into()
        }
    }

    pub(crate) fn diagnostic(&self) -> ServiceDiagnostic {
        let status = if !self.clipboard_available() {
            self.unavailable_label().into()
        } else {
            let base = format!(
                "{}(公{}/收{}/装{}/供{}/呈{}/败{}) · 格式：{}",
                if self.status.enabled { "开" } else { "关" },
                self.status.announced,
                self.status.received,
                self.status.installed,
                self.status.served,
                self.status.rendered,
                self.status.failed,
                self.current_formats(),
            );
            if self.status.enabled
                && (self.status.paste_active || self.status.paste_rate_bytes_per_sec > 0)
            {
                format!(
                    "{base} · 粘贴 {}",
                    format_paste_rate(self.status.paste_rate_bytes_per_sec)
                )
            } else {
                base
            }
        };
        ServiceDiagnostic {
            slot: ServiceSlot {
                name: "剪贴板",
                status,
            },
            error: self.last_error.clone(),
        }
    }

    #[cfg(test)]
    pub(crate) fn from_test_status(status: ClipboardStatus) -> Self {
        Self::from_test_status_with_peers(status, Vec::new())
    }

    #[cfg(test)]
    pub(crate) fn from_test_status_with_peers(
        status: ClipboardStatus,
        peers: Vec<(String, bool)>,
    ) -> Self {
        let last_error = diagnostics::sync_error(None, status.last_error.clone());
        Self {
            status,
            peers,
            last_error,
        }
    }

    #[cfg(feature = "host-runtime")]
    pub(crate) fn from_snapshot(snapshot: crate::node::backend::ClipboardSnapshot) -> Self {
        let last_error = diagnostics::sync_error(None, snapshot.status.last_error.clone());
        Self {
            status: snapshot.status,
            peers: snapshot.peers,
            last_error,
        }
    }
}

pub(crate) fn panel(ui: Ui) -> AnyElement {
    let p = UiPalette::light();
    let available = computed(move || {
        ui.state.with(|state| {
            state
                .clipboard
                .as_ref()
                .is_some_and(Panel::clipboard_available)
        })
    });
    let enabled = computed(move || {
        ui.state.with(|state| {
            state
                .clipboard
                .as_ref()
                .is_some_and(|panel| panel.status.enabled)
        })
    });
    let show_controls = computed(move || available.get() || enabled.get());
    let unavailable = computed(move || {
        ui.state.with(|state| {
            state
                .clipboard
                .as_ref()
                .map_or("剪贴板状态暂不可用。", Panel::unavailable_label)
        })
    });

    let switch_label = move || {
        if enabled.get() {
            "关闭剪贴板接力"
        } else {
            "开启剪贴板接力"
        }
    };
    ui_kit::row_list(p)
        .child(
            ui_kit::row_item(p, true)
                .child(
                    view()
                        .flex_col()
                        .gap(px(4.0))
                        .child(
                            view()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap(px(8.0))
                                .child(
                                    text("通用剪贴板")
                                        .text_size(px(14.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.text_1),
                                )
                                .child(when(show_controls, move || {
                                    dynamic(move || {
                                        if enabled.get() {
                                            badge("剪贴板已开启", Tone::Green, p)
                                        } else {
                                            badge("剪贴板已关闭", Tone::Neutral, p)
                                        }
                                    })
                                })),
                        )
                        .child(when(
                            move || show_controls.get() && ui.developer_debug.get(),
                            move || {
                                text(move || {
                                    ui.state.with(|state| {
                                        state.clipboard.as_ref().map_or_else(String::new, |panel| {
                                            format!("当前格式：{}", panel.current_formats())
                                        })
                                    })
                                })
                                .text_size(px(12.5))
                                .text_color(p.text_2)
                            },
                        )),
                )
                .child(when(show_controls, move || {
                    clipboard_button(
                        move || SharedString::from(switch_label()),
                        ButtonVariant::Secondary,
                        p,
                        move || ui.send(Action::ClipboardEnabled(!enabled.get_untracked())),
                    )
                    .selected(enabled)
                })),
        )
        .child(when(
            move || !available.get(),
            move || {
                ui_kit::row_sub_item(p, false).child(
                    text(move || unavailable.get())
                        .text_size(px(12.5))
                        .text_color(p.text_2),
                )
            },
        ))
        .child(when(show_controls, move || participants(ui, p)))
        .child(when(
            move || show_controls.get() && ui.developer_debug.get(),
            move || relay_summary(ui, p),
        ))
        .child(dynamic(move || {
            if !show_controls.get() || ui.developer_debug.get() {
                return None;
            }
            ui.state.with(|state| {
                let panel = state.clipboard.as_ref()?;
                if let Some(error) = &panel.last_error {
                    return Some(inline_note(
                        sanitize_diagnostic_text(&error.text),
                        Tone::Red,
                        p,
                    ));
                }
                (panel.status.enabled && panel.status.paste_active).then(|| {
                    inline_note(
                        format!(
                            "正在粘贴 · {}",
                            format_paste_rate(panel.status.paste_rate_bytes_per_sec)
                        ),
                        Tone::Blue,
                        p,
                    )
                })
            })
        }))
        .into_element()
}

// A relay refresh can change both names while the same press target has focus.
fn clipboard_button(
    label: impl Fn() -> SharedString + Copy + 'static,
    variant: ButtonVariant,
    p: UiPalette,
    on_press: impl Fn() + 'static,
) -> nsh_base::ButtonElement {
    ui_kit::action_button_sm("", variant, p, on_press)
        .gap(px(0.0))
        .accessibility_label(move || Some(label()))
        .child(text(label))
}

fn relay_summary(ui: Ui, p: UiPalette) -> View {
    let error = computed(move || {
        ui.state.with(|state| {
            let error = state.clipboard.as_ref()?.last_error.as_ref()?;
            Some(format!(
                "最近错误：{}",
                sanitize_diagnostic_text(&error.text)
            ))
        })
    });
    ui_kit::row_sub_item(p, false)
        .flex_col()
        .items_start()
        .gap(px(3.0))
        .text_size(px(11.5))
        .text_color(p.text_3)
        .child(text(move || {
            ui.state.with(|state| {
                let Some(panel) = &state.clipboard else {
                    return String::new();
                };
                format!(
                    "公告 {} · 接收 {} · 安装 {} · 供数 {} · 正文 {} · 呈现 {} · 失败 {}",
                    panel.status.announced,
                    panel.status.received,
                    panel.status.installed,
                    panel.status.served,
                    format_bytes(panel.status.body_bytes),
                    panel.status.rendered,
                    panel.status.failed,
                )
            })
        }))
        .child(text(move || {
            ui.state.with(|state| {
                let Some(panel) = &state.clipboard else {
                    return String::new();
                };
                if panel.status.enabled
                    && (panel.status.paste_active || panel.status.paste_rate_bytes_per_sec > 0)
                {
                    format!(
                        "粘贴速率：{}（进行中）",
                        format_paste_rate(panel.status.paste_rate_bytes_per_sec)
                    )
                } else {
                    format!("粘贴速率：{}", format_paste_rate(0))
                }
            })
        }))
        .child(dynamic(move || {
            error
                .get()
                .map(|message| inline_note(message, Tone::Red, p))
        }))
}

fn participants(ui: Ui, p: UiPalette) -> View {
    let peer_ids = computed(move || {
        ui.state.with(|state| {
            state.clipboard.as_ref().map_or_else(Vec::new, |panel| {
                panel
                    .peers
                    .iter()
                    .map(|(peer, _)| peer.clone())
                    .collect::<Vec<_>>()
            })
        })
    });
    let authorized = computed(move || {
        ui.state.with(|state| {
            state.clipboard.as_ref().map_or(0, |panel| {
                panel.peers.iter().filter(|(_, allowed)| *allowed).count()
            })
        })
    });

    view()
        .flex_col()
        .child(
            ui_kit::row_item(p, true)
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(8.0))
                        .child(icon_view(UiIcon::Desktop, 16.0, p.text_2))
                        .child(text("本机剪贴板").text_size(px(13.0)).text_color(p.text_1)),
                )
                .child(dynamic(move || {
                    let count = authorized.get();
                    badge(
                        format!("已授权 {count} 台对端"),
                        if count > 0 { Tone::Blue } else { Tone::Neutral },
                        p,
                    )
                })),
        )
        .child(when(
            move || peer_ids.with(Vec::is_empty),
            move || {
                ui_kit::row_item(p, true).child(
                    text("没有可配置的对端设备。")
                        .text_size(px(12.5))
                        .text_color(p.text_2),
                )
            },
        ))
        .child(each(peer_ids, String::clone, move |peer, _| {
            let allowed = computed(move || {
                peer.with(|id| {
                    ui.state.with(|state| {
                        state
                            .clipboard
                            .as_ref()
                            .is_some_and(|panel| panel.peer_allowed(id))
                    })
                })
            });
            let name = computed(move || {
                peer.with(|id| ui.state.with(|state| peer_label(&state.devices, id)))
            });
            let label = computed(move || {
                let verb = if allowed.get() { "禁止" } else { "允许" };
                SharedString::from(format!("{verb} {}", name.get()))
            });
            ui_kit::row_item(p, true)
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            text(move || name.get())
                                .text_size(px(13.0))
                                .text_color(p.text_1),
                        )
                        .child(dynamic(move || {
                            if allowed.get() {
                                badge("已允许", Tone::Green, p)
                            } else {
                                badge("未授权", Tone::Neutral, p)
                            }
                        })),
                )
                .child(
                    clipboard_button(
                        move || label.get(),
                        ButtonVariant::Soft,
                        p,
                        move || {
                            ui.send(Action::ClipboardAccess(
                                peer.get_untracked(),
                                !allowed.get_untracked(),
                            ));
                        },
                    )
                    .bg(move || {
                        if allowed.get() {
                            p.bg_card
                        } else {
                            p.bg_subtle
                        }
                    })
                    .border_color(move || {
                        if allowed.get() {
                            p.border_strong
                        } else {
                            p.border
                        }
                    }),
                )
        }))
}

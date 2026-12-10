#[cfg(any(test, feature = "host-runtime"))]
use crate::diagnostics;
use crate::{
    Ui, control,
    diagnostics::{
        DiagnosticError, ServiceDiagnostic, ServiceSlot, sanitize_diagnostic_text,
    },
    node::Action,
    peer_label,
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
    let has_error = computed(move || {
        ui.state.with(|state| {
            state
                .clipboard
                .as_ref()
                .and_then(|panel| panel.last_error.as_ref())
                .is_some()
        })
    });
    let peer_ids = computed(move || {
        ui.state.with(|state| {
            state
                .clipboard
                .as_ref()
                .map(|panel| {
                    panel
                        .peers
                        .iter()
                        .map(|(peer, _)| peer.clone())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        })
    });

    view()
        .gap_3()
        .child(when(
            move || !available.get(),
            move || {
                text(move || {
                    ui.state.with(|state| match &state.clipboard {
                        None => "剪贴板状态暂不可用。",
                        Some(panel) => panel.unavailable_label(),
                    })
                })
                .into_element()
            },
        ))
        .child(when(
            move || available.get() || enabled.get(),
            move || {
                view()
                    .gap_3()
                    .child(text(move || {
                        if enabled.get() {
                            "剪贴板已开启"
                        } else {
                            "剪贴板已关闭"
                        }
                    }))
                    .child(control(
                        move || {
                            if enabled.get() {
                                "关闭剪贴板接力"
                            } else {
                                "开启剪贴板接力"
                            }
                        },
                        move || {
                            let current = ui.state.with_untracked(|state| {
                                state
                                    .clipboard
                                    .as_ref()
                                    .is_some_and(|panel| panel.status.enabled)
                            });
                            ui.send(Action::ClipboardEnabled(!current));
                        },
                    ))
                    .child(
                        view()
                            .gap_2()
                            .child(text(move || {
                                ui.state.with(|state| {
                                    let Some(panel) = &state.clipboard else {
                                        return String::new();
                                    };
                                    format!("当前格式：{}", panel.current_formats())
                                })
                            }))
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
                                        && (panel.status.paste_active
                                            || panel.status.paste_rate_bytes_per_sec > 0)
                                    {
                                        format!(
                                            "粘贴速率：{}（进行中）",
                                            format_paste_rate(
                                                panel.status.paste_rate_bytes_per_sec
                                            )
                                        )
                                    } else {
                                        format!("粘贴速率：{}", format_paste_rate(0))
                                    }
                                })
                            })),
                    )
                    .child(when(
                        move || has_error.get(),
                        move || {
                            text(move || {
                                ui.state.with(|state| {
                                    state
                                        .clipboard
                                        .as_ref()
                                        .and_then(|panel| panel.last_error.as_ref())
                                        .map(|error| {
                                            format!(
                                                "最近错误：{}",
                                                sanitize_diagnostic_text(&error.text)
                                            )
                                        })
                                        .unwrap_or_default()
                                })
                            })
                            .into_element()
                        },
                    ))
                    .child(each(
                        peer_ids,
                        |peer| peer.clone(),
                        move |peer, _| {
                            control(
                                move || {
                                    let peer_id = peer.get();
                                    ui.state.with(|state| {
                                        let allowed = state
                                            .clipboard
                                            .as_ref()
                                            .is_some_and(|panel| panel.peer_allowed(&peer_id));
                                        format!(
                                            "{} {}",
                                            if allowed { "禁止" } else { "允许" },
                                            peer_label(&state.devices, &peer_id)
                                        )
                                    })
                                },
                                move || {
                                    let peer_id = peer.get_untracked();
                                    let allowed = ui.state.with_untracked(|state| {
                                        state
                                            .clipboard
                                            .as_ref()
                                            .is_some_and(|panel| panel.peer_allowed(&peer_id))
                                    });
                                    ui.send(Action::ClipboardAccess(peer_id, !allowed));
                                },
                            )
                        },
                    ))
                    .into_element()
            },
        ))
        .into_element()
}

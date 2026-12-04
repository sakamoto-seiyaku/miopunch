use std::sync::atomic::{AtomicU64, Ordering};

use nsh_base::theme;
#[cfg(any(windows, test))]
use nsh_core::element::when;
use nsh_core::{
    element::{self, AnyElement},
    prelude::*,
};

#[cfg(any(windows, test))]
use crate::shell_path;
use crate::{Ui, control, node};

static NEXT_ERROR_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DiagnosticError {
    pub(crate) seq: u64,
    pub(crate) text: String,
}

pub(crate) fn next_error_seq() -> u64 {
    NEXT_ERROR_SEQ.fetch_add(1, Ordering::Relaxed)
}

pub(crate) fn record_error(raw: impl AsRef<str>) -> Option<DiagnosticError> {
    let text = sanitize_diagnostic_text(raw.as_ref());
    if text.is_empty() {
        return None;
    }
    Some(DiagnosticError {
        seq: next_error_seq(),
        text,
    })
}

/// Keeps the existing sequence number when an unchanged error persists across
/// periodic refreshes, allocates a newer sequence when a new/changed error
/// appears, and clears to `None` when the error resolves.
pub(crate) fn sync_error(
    prev: Option<&DiagnosticError>,
    raw: Option<String>,
) -> Option<DiagnosticError> {
    let text = raw
        .map(|value| sanitize_diagnostic_text(&value))
        .filter(|value| !value.is_empty())?;
    if let Some(previous) = prev
        && previous.text == text
    {
        return Some(previous.clone());
    }
    Some(DiagnosticError {
        seq: next_error_seq(),
        text,
    })
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ServiceSlot {
    pub(crate) name: &'static str,
    pub(crate) status: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ServiceDiagnostic {
    pub(crate) slot: ServiceSlot,
    pub(crate) error: Option<DiagnosticError>,
}

#[cfg(any(windows, test))]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PeerDiagnostic {
    pub(crate) label: String,
    pub(crate) connected: bool,
    pub(crate) path_count: usize,
    pub(crate) route: String,
    pub(crate) rtt: String,
    pub(crate) lost_packets: String,
    pub(crate) ping_note: String,
}

#[cfg(any(windows, test))]
impl PeerDiagnostic {
    pub(crate) fn compact_connected(&self) -> String {
        format!(
            "{}({}, RTT {}, 丢包 {})",
            self.label, self.route, self.rtt, self.lost_packets
        )
    }

    pub(crate) fn clipboard_line(&self) -> String {
        if self.connected {
            format!(
                "{} · 1 会话 / {} 路径 · {} · RTT {} · 丢包 {}{}",
                self.label,
                self.path_count,
                self.route,
                self.rtt,
                self.lost_packets,
                self.ping_note
            )
        } else {
            format!("{} · 0 会话 · 当前无连接{}", self.label, self.ping_note)
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct LinkDiagnostic {
    pub(crate) link_line: String,
    pub(crate) peer_lines: Vec<String>,
    pub(crate) log_name: Option<String>,
    pub(crate) latest_error: Option<DiagnosticError>,
}

impl LinkDiagnostic {
    #[cfg(not(any(windows, test)))]
    fn fallback(total_peers: usize) -> Self {
        Self {
            link_line: format!("链路：会话 0/{total_peers} · 当前无连接 · 未就绪"),
            peer_lines: Vec::new(),
            log_name: None,
            latest_error: None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Summary {
    pub(crate) link_line: String,
    pub(crate) peer_lines: Vec<String>,
    pub(crate) services: Vec<ServiceSlot>,
    pub(crate) last_error: Option<String>,
    pub(crate) log_name: Option<String>,
}

impl Summary {
    pub(crate) fn from_snapshot(state: &node::Snapshot) -> Self {
        #[cfg(any(windows, test))]
        let links = state.links.diagnostic(&state.devices);
        #[cfg(not(any(windows, test)))]
        let links = LinkDiagnostic::fallback(state.devices.iter().filter(|device| !device.own).count());

        let mut services = Vec::new();
        let mut errors: Vec<DiagnosticError> = Vec::new();
        if let Some(error) = links.latest_error {
            errors.push(error);
        }

        #[cfg(any(windows, test))]
        {
            let files = state.files.diagnostic();
            services.push(files.slot);
            if let Some(error) = files.error {
                errors.push(error);
            }
        }

        #[cfg(any(windows, test))]
        {
            let desktop_input = state.desktop_input.diagnostic();
            services.push(desktop_input.slot);
            if let Some(error) = desktop_input.error {
                errors.push(error);
            }
        }

        #[cfg(any(windows, test))]
        {
            let stream = state.desktop_stream.diagnostic();
            services.push(stream.slot);
            if let Some(error) = stream.error {
                errors.push(error);
            }
        }

        let clipboard = match &state.clipboard {
            Some(panel) => panel.diagnostic(),
            None => ServiceDiagnostic {
                slot: ServiceSlot {
                    name: "剪贴板",
                    status: "不可用".into(),
                },
                error: None,
            },
        };
        services.push(clipboard.slot);
        if let Some(error) = clipboard.error {
            errors.push(error);
        }

        if let Some(error) = state.last_error.clone() {
            errors.push(error);
        }

        let last_error = errors
            .into_iter()
            .max_by_key(|error| error.seq)
            .map(|error| sanitize_diagnostic_text(&error.text))
            .filter(|text| !text.is_empty());

        Self {
            link_line: links.link_line,
            peer_lines: links.peer_lines,
            services,
            last_error,
            log_name: links.log_name,
        }
    }

    pub(crate) fn link_line(&self) -> &str {
        &self.link_line
    }

    pub(crate) fn services_line(&self) -> String {
        let joined = self
            .services
            .iter()
            .map(|slot| format!("{} {}", slot.name, slot.status))
            .collect::<Vec<_>>()
            .join(" · ");
        format!("服务：{joined}")
    }

    pub(crate) fn error_line(&self) -> String {
        match &self.last_error {
            Some(reason) => format!("最近错误：{reason}"),
            None => "最近错误：无".into(),
        }
    }

    pub(crate) fn to_clipboard_text(&self) -> String {
        let mut lines = vec![
            "MioCube 诊断摘要（不含敏感信息）".to_owned(),
            sanitize_diagnostic_text(self.link_line()),
            self.services_line(),
            self.error_line(),
        ];
        if let Some(name) = &self.log_name {
            lines.push(format!("本次日志：{name}"));
        }
        for peer in &self.peer_lines {
            lines.push(format!("- {}", sanitize_diagnostic_text(peer)));
        }
        lines.join("\n")
    }
}

/// Strips capability URIs, key/token pairs (both inline `k=v`/`k:v` and
/// whitespace-separated `k: v`, `k = v`, `Authorization: Bearer v`), and opaque
/// credential blobs and absolute local paths from diagnostic text.
pub(crate) fn sanitize_diagnostic_text(raw: &str) -> String {
    let parts: Vec<&str> = raw.split_whitespace().collect();
    let mut out = Vec::with_capacity(parts.len());
    let mut index = 0;

    while index < parts.len() {
        let token = parts[index];
        let lower = token.to_ascii_lowercase();

        if lower.contains("miopunch://") || lower.contains("miocube-onboarding://") {
            out.push("[已隐藏链接]".to_owned());
            index += 1;
            continue;
        }

        let trimmed = token.trim_matches(|ch: char| {
            matches!(ch, '"' | '\'' | ',' | ';' | ')' | '(' | '[' | ']' | '{' | '}')
        });
        if looks_like_local_path(trimmed) {
            out.push("[本地路径]".to_owned());
            index += 1;
            continue;
        }

        // Inline `key=value` or `key:value` where `value` is non-empty.
        if let Some((redacted, consume_next)) = try_redact_inline_pair(token, parts.get(index + 1).copied()) {
            out.push(redacted);
            index += if consume_next { 2 } else { 1 };
            continue;
        }

        // Space-separated `key: value` / `key= value` (including `Authorization: Bearer <val>`).
        if let Some(key) = token.strip_suffix(':').or_else(|| token.strip_suffix('='))
            && is_secret_key(key)
        {
            if index + 1 < parts.len() {
                if is_auth_scheme(parts[index + 1]) && index + 2 < parts.len() {
                    out.push(format!("{token} [已隐藏]"));
                    index += 3;
                } else {
                    out.push(format!("{token} [已隐藏]"));
                    index += 2;
                }
                continue;
            }
        }

        // Space-separated `key = value` / `key : value`.
        if is_secret_key(token)
            && index + 2 < parts.len()
            && matches!(parts[index + 1], "=" | ":")
        {
            let sep = parts[index + 1];
            if is_auth_scheme(parts[index + 2]) && index + 3 < parts.len() {
                out.push(format!("{token} {sep} [已隐藏]"));
                index += 4;
            } else {
                out.push(format!("{token} {sep} [已隐藏]"));
                index += 3;
            }
            continue;
        }

        // Standalone `Bearer <token>` / `Basic <token>`.
        if is_auth_scheme(token) && index + 1 < parts.len() {
            out.push(format!("{token} [已隐藏]"));
            index += 2;
            continue;
        }

        if is_opaque_secret_blob(trimmed) {
            out.push("[已隐藏凭据]".to_owned());
        } else {
            out.push(token.to_owned());
        }
        index += 1;
    }

    out.join(" ")
}

fn looks_like_local_path(value: &str) -> bool {
    let bytes = value.as_bytes();
    (value.starts_with('/') && value.len() > 1)
        || (value.starts_with("\\\\") && value.len() > 2)
        || matches!(
            bytes,
            [drive, b':', b'\\' | b'/', ..] if drive.is_ascii_alphabetic()
        )
}

fn try_redact_inline_pair(token: &str, next: Option<&str>) -> Option<(String, bool)> {
    for separator in ['=', ':'] {
        if let Some((key, value)) = token.split_once(separator)
            && !value.is_empty()
            && is_secret_key(key)
        {
            let consume_next = is_auth_scheme(value) && next.is_some();
            return Some((format!("{key}{separator}[已隐藏]"), consume_next));
        }
    }
    None
}

fn is_auth_scheme(token: &str) -> bool {
    let normalized = token.trim_matches(|ch: char| !ch.is_alphanumeric());
    normalized.eq_ignore_ascii_case("bearer") || normalized.eq_ignore_ascii_case("basic")
}

fn is_secret_key(key: &str) -> bool {
    let normalized = key
        .trim_matches(|ch: char| !ch.is_alphanumeric() && ch != '_' && ch != '-')
        .to_ascii_lowercase();
    const SENSITIVE_KEYS: &[&str] = &[
        "secret",
        "token",
        "password",
        "passwd",
        "credential",
        "private_key",
        "privatekey",
        "recovery",
        "authorization",
        "bearer",
        "cookie",
        "apikey",
        "api_key",
        "invite",
        "pair",
        "key",
        "密钥",
        "密码",
        "恢复卡",
        "口令",
    ];
    SENSITIVE_KEYS.iter().any(|needle| normalized.contains(needle))
}

fn is_opaque_secret_blob(value: &str) -> bool {
    if value.len() < 40 {
        return false;
    }
    value.bytes().all(|byte| {
        byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'=' | b'_' | b'-')
    })
}

pub(crate) fn strip(ui: Ui) -> AnyElement {
    let summary = computed(move || ui.state.with(Summary::from_snapshot));

    #[allow(unused_mut)]
    let mut header = view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap_2()
        .child(text("实时诊断"))
        .child(control("复制诊断摘要", move || {
            let text = summary.with_untracked(Summary::to_clipboard_text);
            element::set_clipboard(text);
            ui.message.set("已复制诊断摘要（不含敏感信息）。".into());
        }));

    #[cfg(any(windows, test))]
    {
        let has_log = computed(move || ui.state.with(|state| state.links.has_log()));
        header = header.child(when(
            move || has_log.get(),
            move || {
                control("打开本次日志", move || {
                    let Some(path) = ui.state.with_untracked(|state| state.links.log_path()) else {
                        return;
                    };
                    let path = shell_path(&path);
                    ui.owner.run(|| {
                        spawn(async move {
                            if let Err(error) = element::open_path(path).await {
                                ui.message.set(format!(
                                    "无法打开本次日志 · {}",
                                    sanitize_diagnostic_text(&error.to_string())
                                ));
                            }
                        });
                    });
                })
            },
        ));
    }

    view()
        .p_3()
        .gap_1()
        .rounded(px(8.0))
        .bg(move || theme().muted)
        .child(header)
        .child(text(move || summary.with(|summary| summary.link_line().to_owned())))
        .child(text(move || summary.with(Summary::services_line)))
        .child(text(move || summary.with(Summary::error_line)))
        .into_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_redacts_inline_and_whitespace_separated_secrets() {
        let raw = "dial failed miopunch://invite/secretpayload123 token=abc12345 \
                   token: spacedtok secret = mypass Authorization: Bearer shorttok \
                   Bearer baretok recovery: my-seed \
                   0123456789abcdef0123456789abcdef0123456789abcdef peer=d75a980182b1";
        let clean = sanitize_diagnostic_text(raw);
        for forbidden in [
            "miopunch://invite/",
            "secretpayload123",
            "abc12345",
            "spacedtok",
            "mypass",
            "shorttok",
            "baretok",
            "my-seed",
            "0123456789abcdef0123456789abcdef0123456789abcdef",
        ] {
            assert!(
                !clean.contains(forbidden),
                "secret `{forbidden}` leaked in `{clean}`"
            );
        }
        assert!(clean.contains("[已隐藏链接]"));
        assert!(clean.contains("token=[已隐藏]"));
        assert!(clean.contains("token: [已隐藏]"));
        assert!(clean.contains("secret = [已隐藏]"));
        assert!(clean.contains("Authorization: [已隐藏]"));
        assert!(clean.contains("Bearer [已隐藏]"));
        assert!(clean.contains("recovery: [已隐藏]"));
        assert!(clean.contains("[已隐藏凭据]"));
        // Short 12-char diagnostic IDs stay readable.
        assert!(clean.contains("peer=d75a980182b1"));
    }

    #[test]
    fn summary_excludes_invitation_code_and_redacts_last_error() {
        let mut snapshot = node::Snapshot::default();
        snapshot.code = "miopunch://invite/SUPER_SECRET_INVITE_CODE".into();
        snapshot.last_error = record_error(
            "failed using miocube-onboarding://invite/DO_NOT_LEAK secret = topsecret",
        );
        let summary = Summary::from_snapshot(&snapshot);
        let text = summary.to_clipboard_text();
        assert!(!text.contains("SUPER_SECRET_INVITE_CODE"));
        assert!(!text.contains("DO_NOT_LEAK"));
        assert!(!text.contains("topsecret"));
        assert!(text.contains("[已隐藏链接]"));
        assert!(text.contains("secret = [已隐藏]"));
    }

    #[test]
    fn sync_error_preserves_seq_for_unchanged_error_and_bumps_on_change() {
        let first = sync_error(None, Some("保存失败".into())).expect("first error");
        let same = sync_error(Some(&first), Some("保存失败".into())).expect("same error");
        assert_eq!(same.seq, first.seq);

        let changed = sync_error(Some(&first), Some("权限已撤销".into())).expect("changed error");
        assert!(changed.seq > first.seq);
        assert_eq!(changed.text, "权限已撤销");

        assert!(sync_error(Some(&changed), None).is_none());
    }
}

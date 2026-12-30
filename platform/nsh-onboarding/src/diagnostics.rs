#[cfg(any(test, feature = "host-runtime"))]
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(any(test, all(windows, feature = "host-runtime")))]
use nsh_core::element::when;
use nsh_core::{
    element::{self, AnyElement},
    prelude::*,
};

use crate::{
    Ui, node,
    ui_kit::{self, ButtonVariant},
};
#[cfg(any(test, all(windows, feature = "host-runtime")))]
use crate::{links::LogAccess, shell_path};

#[cfg(any(test, feature = "host-runtime"))]
static NEXT_ERROR_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DiagnosticError {
    pub(crate) seq: u64,
    pub(crate) text: String,
}

#[cfg(any(test, feature = "host-runtime"))]
pub(crate) fn next_error_seq() -> u64 {
    NEXT_ERROR_SEQ.fetch_add(1, Ordering::Relaxed)
}

#[cfg(any(test, feature = "host-runtime"))]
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
#[cfg(any(test, feature = "host-runtime"))]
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

#[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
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

#[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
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
    #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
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
    pub(crate) mode_badge: &'static str,
    pub(crate) mode_line: String,
    pub(crate) link_line: String,
    pub(crate) peer_lines: Vec<String>,
    pub(crate) services: Vec<ServiceSlot>,
    pub(crate) last_error: Option<String>,
    pub(crate) log_name: Option<String>,
    log_notice: Option<String>,
}

impl Summary {
    pub(crate) fn from_snapshot(state: &node::Snapshot) -> Self {
        #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
        let links = state.links.diagnostic(&state.devices);
        #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
        let links =
            LinkDiagnostic::fallback(state.devices.iter().filter(|device| !device.own).count());
        #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
        let log_notice = state.links.log_notice();
        #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
        let log_notice = None;

        let mut services = Vec::new();
        let mut errors: Vec<DiagnosticError> = Vec::new();
        if let Some(error) = links.latest_error {
            errors.push(error);
        }

        #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
        {
            let files = state.files.diagnostic();
            services.push(files.slot);
            if let Some(error) = files.error {
                errors.push(error);
            }
        }

        #[cfg(any(windows, test, not(feature = "host-runtime")))]
        {
            let desktop_input = state.desktop_input.diagnostic();
            services.push(desktop_input.slot);
            if let Some(error) = desktop_input.error {
                errors.push(error);
            }
        }

        #[cfg(any(windows, test, not(feature = "host-runtime")))]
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
        if let Some(error) = state.service_last_error.clone() {
            errors.push(error);
        }

        let last_error = errors
            .into_iter()
            .max_by_key(|error| error.seq)
            .map(|error| sanitize_diagnostic_text(&error.text))
            .filter(|text| !text.is_empty());

        Self {
            mode_badge: state.runtime_mode.badge_label(),
            mode_line: state.runtime_mode.summary_line(),
            link_line: links.link_line,
            peer_lines: links.peer_lines,
            services,
            last_error,
            log_name: links.log_name,
            log_notice,
        }
    }

    pub(crate) fn mode_badge(&self) -> &'static str {
        self.mode_badge
    }

    pub(crate) fn mode_line(&self) -> &str {
        &self.mode_line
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
            sanitize_diagnostic_text(self.mode_line()),
            sanitize_diagnostic_text(self.link_line()),
            self.services_line(),
            self.error_line(),
        ];
        if let Some(name) = &self.log_name {
            lines.push(format!("本次日志：{name}"));
        }
        if let Some(notice) = &self.log_notice {
            lines.push(notice.clone());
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
pub fn sanitize_diagnostic_text(raw: &str) -> String {
    let preprocessed = redact_spaced_windows_paths(raw);
    let parts: Vec<&str> = preprocessed.split_whitespace().collect();
    let mut out = Vec::with_capacity(parts.len());
    let mut index = 0;

    while index < parts.len() {
        let token = parts[index];
        let lower = token.to_ascii_lowercase();

        if lower.contains("miocube://") || lower.contains("miocube-onboarding://") {
            out.push("[已隐藏链接]".to_owned());
            index += 1;
            continue;
        }

        let trimmed = token.trim_matches(|ch: char| {
            matches!(
                ch,
                '"' | '\'' | ',' | ';' | ')' | '(' | '[' | ']' | '{' | '}'
            )
        });
        if looks_like_local_path(trimmed) {
            out.push("[本地路径]".to_owned());
            index += 1;
            continue;
        }

        // Inline `key=value` or `key:value` where `value` is non-empty.
        if let Some((redacted, consume_next)) =
            try_redact_inline_pair(token, parts.get(index + 1).copied())
        {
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
        if is_secret_key(token) && index + 2 < parts.len() && matches!(parts[index + 1], "=" | ":")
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

fn starts_windows_or_unc_path(slice: &str) -> bool {
    let bytes = slice.as_bytes();
    (bytes.len() > 2
        && bytes[0] == b'\\'
        && bytes[1] == b'\\'
        && !bytes[2].is_ascii_whitespace()
        && bytes[2] != b'\\')
        || matches!(
            bytes,
            [drive, b':', b'\\' | b'/', ..] if drive.is_ascii_alphabetic()
        )
}

fn is_path_hard_delimiter(ch: char) -> bool {
    matches!(
        ch,
        '\n' | '\r'
            | '"'
            | '\''
            | '<'
            | '>'
            | '|'
            | '?'
            | '*'
            | '，'
            | '。'
            | '；'
            | '：'
            | '（'
            | '）'
    )
}

#[derive(Clone, Copy, Default)]
struct BracketBalance {
    paren: usize,
    bracket: usize,
    brace: usize,
}

impl BracketBalance {
    fn open(&mut self, ch: char) {
        match ch {
            '(' => self.paren += 1,
            '[' => self.bracket += 1,
            '{' => self.brace += 1,
            _ => {}
        }
    }

    fn try_close(&mut self, ch: char) -> bool {
        match ch {
            ')' if self.paren > 0 => {
                self.paren -= 1;
                true
            }
            ']' if self.bracket > 0 => {
                self.bracket -= 1;
                true
            }
            '}' if self.brace > 0 => {
                self.brace -= 1;
                true
            }
            ')' | ']' | '}' => false,
            _ => true,
        }
    }
}

fn starts_new_path_token(word: &str) -> bool {
    let trimmed = word.trim_start_matches(|ch: char| matches!(ch, '(' | '[' | '{' | '"' | '\''));
    trimmed.starts_with('/') || starts_windows_or_unc_path(trimmed)
}

fn looks_like_path_tail_word(word: &str) -> bool {
    if word.is_empty() || starts_new_path_token(word) || word.contains('=') {
        return false;
    }
    if word.contains('\\') || word.contains('/') {
        return true;
    }
    // File name with extension, optionally followed by `:line[:col]` and trailing punctuation.
    let trimmed = word.trim_end_matches(|ch: char| matches!(ch, ',' | ';' | ':' | ')' | ']' | '}'));
    let base = trimmed.split(':').next().unwrap_or(trimmed);
    if let Some((stem, ext)) = base.rsplit_once('.')
        && !stem.is_empty()
        && (1..=8).contains(&ext.len())
        && ext.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return true;
    }
    false
}

/// Redacts Windows drive paths (`C:\Users\Alice Smith\...`) and UNC paths
/// (`\\server\My Share\...`) including segments containing spaces before
/// whitespace tokenization runs.
fn redact_spaced_windows_paths(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut cursor = 0;
    let bytes = raw.as_bytes();

    while cursor < raw.len() {
        let rest = &raw[cursor..];
        let prev_char = raw[..cursor].chars().next_back();
        let boundary_ok = prev_char.is_none_or(|ch| {
            ch.is_whitespace()
                || matches!(
                    ch,
                    '"' | '\'' | '(' | '[' | '{' | '=' | ':' | ',' | ';' | '：' | '（' | '，'
                )
        });

        // Quoted Windows/UNC path: `"C:\Users\Alice Smith\file.txt"`
        if (rest.starts_with('"') || rest.starts_with('\'')) && rest.len() > 3 {
            let quote = bytes[cursor] as char;
            let after_quote = &rest[1..];
            if starts_windows_or_unc_path(after_quote) {
                let end_rel = after_quote
                    .find(|ch| ch == quote || ch == '\n' || ch == '\r')
                    .map_or(after_quote.len(), |pos| {
                        if after_quote.as_bytes()[pos] == quote as u8 {
                            pos + 1
                        } else {
                            pos
                        }
                    });
                out.push_str("[本地路径]");
                cursor += 1 + end_rel;
                continue;
            }
        }

        if boundary_ok && starts_windows_or_unc_path(rest) {
            let span_len = scan_windows_path_span(rest);
            out.push_str("[本地路径]");
            cursor += span_len;
            continue;
        }

        let ch = rest.chars().next().unwrap();
        out.push(ch);
        cursor += ch.len_utf8();
    }

    out
}

fn scan_windows_path_span(rest: &str) -> usize {
    // 1. Consume the initial non-whitespace path token up to a hard delimiter,
    //    unmatched outer closing bracket, or trailing colon.
    let mut balance = BracketBalance::default();
    let mut end = consume_path_word(rest, 0, &mut balance);

    // 2. Extend across spaces while subsequent words still belong to the same
    //    Windows/UNC path (either another `\`/`/` appears before any hard
    //    delimiter, or the immediately following word is a filename with an
    //    extension or continuation segment).
    loop {
        let after = &rest[end..];
        let space_len = after
            .bytes()
            .take_while(|b| *b == b' ' || *b == b'\t')
            .count();
        if space_len == 0 {
            break;
        }
        let word_start = end + space_len;
        let mut next_balance = balance;
        let word_end = consume_path_word(rest, word_start, &mut next_balance);
        if word_end == word_start {
            break;
        }
        let next_word = &rest[word_start..word_end];
        // Stop before another path root or key=value / URL token.
        if starts_new_path_token(next_word) || next_word.contains("://") || next_word.contains('=')
        {
            break;
        }
        if looks_like_path_tail_word(next_word) {
            end = word_end;
            balance = next_balance;
            continue;
        }
        // Look ahead up to the next hard delimiter (at most 4 space-separated
        // words) to see if a path separator (`\` or `/`) or file extension
        // closes a multi-word directory/file component like `Alice Marie Smith\Docs`.
        let mut probe = word_end;
        let mut probe_balance = next_balance;
        let mut found_continuation = false;
        for _ in 0..4 {
            let rem = &rest[probe..];
            let sp = rem
                .bytes()
                .take_while(|b| *b == b' ' || *b == b'\t')
                .count();
            if sp == 0 {
                break;
            }
            let ws = probe + sp;
            let we = consume_path_word(rest, ws, &mut probe_balance);
            if we == ws {
                break;
            }
            let w = &rest[ws..we];
            if starts_new_path_token(w) || w.contains("://") || w.contains('=') {
                break;
            }
            if looks_like_path_tail_word(w) {
                end = we;
                balance = probe_balance;
                found_continuation = true;
                break;
            }
            probe = we;
        }
        if !found_continuation {
            break;
        }
    }

    // Trim trailing sentence punctuation (`,` or `;` or `:`) that terminates
    // the path in prose rather than belonging inside a component.
    while end > 0 {
        let Some(last) = rest[..end].chars().next_back() else {
            break;
        };
        if matches!(last, ',' | ';' | ':') {
            end -= last.len_utf8();
        } else {
            break;
        }
    }

    end
}

fn consume_path_word(text: &str, start: usize, balance: &mut BracketBalance) -> usize {
    let mut idx = start;
    let slice = &text[start..];
    for (rel, ch) in slice.char_indices() {
        if ch.is_whitespace() || is_path_hard_delimiter(ch) {
            break;
        }
        // Keep legal filename brackets (`[Private]`, `(1)`, `{id}`) inside
        // path components, but stop before an unmatched outer closer such as
        // `(C:\work\file.txt)`.
        if matches!(ch, '(' | '[' | '{') {
            balance.open(ch);
        } else if matches!(ch, ')' | ']' | '}') && !balance.try_close(ch) {
            break;
        }
        // Treat `:` as a delimiter when followed by whitespace or end-of-string
        // (e.g. `C:\Program Files\app.exe: access denied`), while keeping
        // drive letters (`C:\`) and `:line:col` suffixes intact.
        if ch == ':' && start + rel > start + 1 {
            let after_colon = &slice[rel + 1..];
            if after_colon.is_empty()
                || after_colon.starts_with(char::is_whitespace)
                || after_colon.starts_with(is_path_hard_delimiter)
            {
                break;
            }
        }
        idx = start + rel + ch.len_utf8();
    }
    idx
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
    try_redact_url_secrets(token).map(|redacted| (redacted, false))
}

/// Redacts embedded credentials (`scheme://user:pass@host`) and sensitive query
/// parameters (`?token=...&api_key=...`) inside URL tokens or `key=url` pairs.
fn try_redact_url_secrets(token: &str) -> Option<String> {
    let scheme_pos = token.find("://")?;
    let after_scheme = scheme_pos + 3;
    let rest = &token[after_scheme..];
    let mut changed = false;

    // 1. Redact `userinfo@` inside the authority component (`scheme://user:pass@host`).
    let authority_end = rest
        .find(|ch| matches!(ch, '/' | '?' | '#'))
        .unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let tail = &rest[authority_end..];

    let mut out = String::with_capacity(token.len());
    out.push_str(&token[..after_scheme]);
    if let Some(at_pos) = authority.rfind('@') {
        out.push_str("[已隐藏]@");
        out.push_str(&authority[at_pos + 1..]);
        changed = true;
    } else {
        out.push_str(authority);
    }

    // 2. Redact sensitive `k=v` parameters in the query string (`?...`) and fragment.
    if let Some(q_pos) = tail.find('?') {
        out.push_str(&tail[..=q_pos]);
        let after_q = &tail[q_pos + 1..];
        let (query, frag) = match after_q.find('#') {
            Some(f_pos) => (&after_q[..f_pos], Some(&after_q[f_pos..])),
            None => (after_q, None),
        };
        for (idx, part) in query.split('&').enumerate() {
            if idx > 0 {
                out.push('&');
            }
            if let Some((k, v)) = part.split_once('=')
                && !v.is_empty()
                && is_secret_key(k)
            {
                let suffix: String = v
                    .chars()
                    .rev()
                    .take_while(|ch| matches!(ch, ',' | ';' | ')' | ']' | '}' | '"' | '\''))
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect();
                out.push_str(k);
                out.push_str("=[已隐藏]");
                out.push_str(&suffix);
                changed = true;
            } else {
                out.push_str(part);
            }
        }
        if let Some(frag) = frag {
            out.push_str(frag);
        }
    } else {
        out.push_str(tail);
    }

    changed.then_some(out)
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
        "passphrase",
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
    SENSITIVE_KEYS
        .iter()
        .any(|needle| normalized.contains(needle))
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
    let p = ui.palette();
    let summary = computed(move || ui.state.with(Summary::from_snapshot));
    #[cfg(target_os = "android")]
    return element::when(
        move || ui_kit::compact_android(true, ui.devices_home.width.get()),
        move || compact_strip(ui, summary, p),
    )
    .otherwise(move || desktop_strip(ui, summary, p))
    .into_element();
    #[cfg(not(target_os = "android"))]
    desktop_strip(ui, summary, p)
}

#[cfg(target_os = "android")]
fn compact_strip(ui: Ui, summary: Memo<Summary>, p: ui_kit::UiPalette) -> AnyElement {
    view()
        .w_full()
        .flex_shrink_0()
        .flex_col()
        .gap(px(2.0))
        .bg(p.bg_subtle)
        .border_t_1()
        .border_color(p.border)
        .px(px(14.0))
        .pt(px(6.0))
        .child(
            text(move || summary.with(|s| format!("{} · {}", s.mode_badge(), s.link_line())))
                .w_full()
                .truncate()
                .text_size(px(12.0))
                .text_color(p.text_2),
        )
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .gap(px(8.0))
                .child(ui_kit::link_button(
                    "实时诊断",
                    p.text_2,
                    p,
                    move || {
                        ui.open_diag(None);
                    },
                ))
                .child(ui_kit::action_button_xs(
                    "复制诊断摘要",
                    ButtonVariant::Secondary,
                    p,
                    move || {
                        let _ = element::set_clipboard_text(summary.with_untracked(Summary::to_clipboard_text));
                        ui.message.set("已复制诊断摘要（不含敏感信息）。".into());
                    },
                )),
        )
        .into_element()
}

fn desktop_strip(ui: Ui, summary: Memo<Summary>, p: ui_kit::UiPalette) -> AnyElement {
    let tun_text = computed(move || {
        ui.state.with(|s| match s.virtual_network.as_ref() {
            Some(vn) if vn.enabled => format!("TUN:{}", vn.pool.ipv4_cidr),
            _ => "TUN:OFF".to_owned(),
        })
    });
    let svc_up = computed(move || {
        ui.state.with(|s| {
            !matches!(
                s.runtime_mode,
                crate::node::RuntimeMode::ServiceAttached {
                    pipe_connected: false,
                    ..
                }
            ) && !s.network_paused
        })
    });
    view()
        .w_full()
        .h(px(30.0))
        .flex_shrink_0()
        .bg(p.bg_subtle)
        .border_t_1()
        .border_color(p.border)
        .px(px(16.0))
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .flex_1()
                .min_w(px(0.0))
                .child(
                    view()
                        .size(px(7.0))
                        .flex_shrink_0()
                        .rounded_full()
                        .bg(move || if svc_up.get() { p.green } else { p.amber }),
                )
                .child(
                    text(move || {
                        let svc = if svc_up.get() { "SVC:UP" } else { "SVC:DOWN" };
                        let tun = tun_text.get();
                        summary.with(|s| format!("{svc}  ·  {}  ·  {tun}", s.link_line()))
                    })
                    .flex_1()
                    .min_w(px(0.0))
                    .text_size(px(11.0))
                    .text_color(p.text_2)
                    .truncate(),
                ),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .flex_shrink_0()
                .child(ui_kit::action_button_xs(
                    "打开自诊断",
                    ButtonVariant::Secondary,
                    p,
                    move || {
                        ui.open_diag(None);
                    },
                )),
        )
        .into_element()
}

pub(crate) fn log_available(ui: Ui) -> bool {
    #[cfg(any(test, all(windows, feature = "host-runtime")))]
    return ui.state.with(|state| state.links.log_access().is_some());
    #[cfg(not(any(test, all(windows, feature = "host-runtime"))))]
    {
        let _ = ui;
        false
    }
}

pub(crate) fn open_log(ui: Ui) {
    #[cfg(any(test, all(windows, feature = "host-runtime")))]
    match ui
        .state
        .with_untracked(|state| state.links.log_access().cloned())
    {
        Some(LogAccess::Local(path)) => {
            let path = shell_path(&path);
            ui.owner.run(|| {
                spawn(async move {
                    if let Err(error) = element::open_path(path).await {
                        ui.message.set(format!(
                            "无法打开本次日志 · {}",
                            sanitize_diagnostic_text(&error.to_string())
                        ));
                    }
                })
            });
        }
        Some(LogAccess::Redacted(_)) => {
            #[cfg(feature = "host-runtime")]
            export_redacted_log(ui);
        }
        None => {}
    }
    #[cfg(not(any(test, all(windows, feature = "host-runtime"))))]
    let _ = ui;
}

/// Offer the redacted report even when live developer diagnostics are hidden.
pub(crate) fn diagnostics_panel(ui: Ui) -> AnyElement {
    let palette = ui.palette();
    let summary = computed(move || ui.state.with(Summary::from_snapshot));

    let header = view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap_2()
        .child(text("诊断与日志"))
        .child(text(move || {
            summary.with(|summary| format!("[{}]", summary.mode_badge()))
        }));
    #[cfg(any(test, all(windows, feature = "host-runtime")))]
    let header = header.child(when(
        move || log_available(ui),
        move || {
            crate::control(
                move || {
                    ui.state.with(|state| match state.links.log_access() {
                        Some(LogAccess::Redacted(_)) => "导出脱敏日志",
                        _ => "打开本次日志",
                    })
                },
                move || open_log(ui),
            )
        },
    ));

    ui_kit::card(palette)
        .gap_1()
        .child(header)
        .child(element::when(
            move || summary.with(|s| s.log_notice.is_some()),
            move || text(move || summary.with(|s| s.log_notice.clone().unwrap_or_default())),
        ))
        .child(
            element::when(ui.developer_debug, move || {
                view()
                    .gap_1()
                    .child(text(move || summary.with(|s| s.mode_line().to_owned())))
                    .child(text(move || summary.with(|s| s.link_line().to_owned())))
                    .child(text(move || summary.with(Summary::services_line)))
                    .child(text(move || summary.with(Summary::error_line)))
            })
            .otherwise(move || {
                ui_kit::action_button_sm(
                    "复制脱敏诊断摘要",
                    ButtonVariant::Secondary,
                    palette,
                    move || {
                        let _ = element::set_clipboard_text(summary.with_untracked(Summary::to_clipboard_text));
                        ui.message.set("已复制诊断摘要（不含敏感信息）。".into());
                    },
                )
                .self_start()
            }),
        )
        .into_element()
}

#[cfg(all(feature = "host-runtime", any(windows, test)))]
fn export_redacted_log(ui: Ui) {
    ui.owner.run(|| {
        spawn(async move {
            let path = match nsh_core::file_dialog::FileDialog::new()
                .title("导出脱敏日志")
                .file_name("MioCube-脱敏日志.txt")
                .save_file()
                .await
            {
                Ok(Some(path)) => path,
                Ok(None) => return,
                Err(_) => {
                    ui.message.set("无法打开保存窗口。".into());
                    return;
                }
            };
            let (receipt, result) = tokio::sync::oneshot::channel();
            ui.send(node::Action::ExportDiagnosticLog { path, receipt });
            let message = match result.await {
                Ok(Ok(())) => "脱敏日志已写入你选的位置。".into(),
                Ok(Err(error)) => {
                    format!("无法导出脱敏日志 · {}", sanitize_diagnostic_text(&error))
                }
                Err(_) => "后台节点未响应日志导出。".into(),
            };
            ui.message.set(message);
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_redacts_inline_and_whitespace_separated_secrets() {
        let raw = "dial failed miocube://invite/secretpayload123 token=abc12345 \
                   token: spacedtok secret = mypass Authorization: Bearer shorttok \
                   Bearer baretok recovery: my-seed \
                   0123456789abcdef0123456789abcdef0123456789abcdef peer=d75a980182b1";
        let clean = sanitize_diagnostic_text(raw);
        for forbidden in [
            "miocube://invite/",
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
        snapshot.code = "miocube://invite/SUPER_SECRET_INVITE_CODE".into();
        snapshot.last_error =
            record_error("failed using miocube-onboarding://invite/DO_NOT_LEAK secret = topsecret");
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

    #[test]
    fn service_error_refresh_keeps_seq_and_clearing_preserves_local_error() {
        let mut snapshot = node::Snapshot::default();
        snapshot.service_last_error = sync_error(
            snapshot.service_last_error.as_ref(),
            Some("远端服务错误".into()),
        );
        let initial_remote_seq = snapshot
            .service_last_error
            .as_ref()
            .expect("remote error recorded")
            .seq;
        assert_eq!(
            Summary::from_snapshot(&snapshot).last_error.as_deref(),
            Some("远端服务错误")
        );

        snapshot.last_error = record_error("本地动作失败");
        assert_eq!(
            Summary::from_snapshot(&snapshot).last_error.as_deref(),
            Some("本地动作失败")
        );

        // Repeating the same remote snapshot error keeps its original seq and
        // must not overtake the newer local action error.
        snapshot.service_last_error = sync_error(
            snapshot.service_last_error.as_ref(),
            Some("远端服务错误".into()),
        );
        assert_eq!(
            snapshot.service_last_error.as_ref().map(|entry| entry.seq),
            Some(initial_remote_seq)
        );
        assert_eq!(
            Summary::from_snapshot(&snapshot).last_error.as_deref(),
            Some("本地动作失败")
        );

        // Clearing the remote snapshot error must not wipe the local error.
        snapshot.service_last_error = sync_error(snapshot.service_last_error.as_ref(), None);
        assert!(snapshot.service_last_error.is_none());
        assert_eq!(
            Summary::from_snapshot(&snapshot).last_error.as_deref(),
            Some("本地动作失败")
        );

        // A genuinely new remote error allocates a newer seq and becomes latest.
        snapshot.service_last_error = sync_error(
            snapshot.service_last_error.as_ref(),
            Some("远端端口不可用".into()),
        );
        assert_eq!(
            Summary::from_snapshot(&snapshot).last_error.as_deref(),
            Some("远端端口不可用")
        );

        // Clearing both remote and local errors produces no diagnostic error.
        snapshot.last_error = None;
        snapshot.service_last_error = sync_error(snapshot.service_last_error.as_ref(), None);
        assert_eq!(Summary::from_snapshot(&snapshot).last_error, None);
    }

    #[test]
    fn service_log_status_syncs_error_seq_and_clears_when_both_none() {
        let mut snapshot = node::Snapshot::default();
        snapshot
            .links
            .set_log_status(None, Some("服务日志初始化失败".into()));
        let first_seq = snapshot
            .links
            .diagnostic(&snapshot.devices)
            .latest_error
            .expect("log error recorded")
            .seq;
        assert_eq!(
            Summary::from_snapshot(&snapshot).last_error.as_deref(),
            Some("服务日志初始化失败")
        );

        snapshot.last_error = record_error("本地操作失败");
        assert_eq!(
            Summary::from_snapshot(&snapshot).last_error.as_deref(),
            Some("本地操作失败")
        );

        // Repeated identical log error must keep its original seq.
        snapshot
            .links
            .set_log_status(None, Some("服务日志初始化失败".into()));
        assert_eq!(
            snapshot
                .links
                .diagnostic(&snapshot.devices)
                .latest_error
                .map(|entry| entry.seq),
            Some(first_seq)
        );
        assert_eq!(
            Summary::from_snapshot(&snapshot).last_error.as_deref(),
            Some("本地操作失败")
        );

        // Clearing both path and log error clears the stale log diagnostic.
        snapshot.links.set_log_status(None, None);
        assert!(
            snapshot
                .links
                .diagnostic(&snapshot.devices)
                .latest_error
                .is_none()
        );
        assert_eq!(
            Summary::from_snapshot(&snapshot).last_error.as_deref(),
            Some("本地操作失败")
        );

        // A new log error gets a higher seq. An existing readable part does
        // not change the writer's health or allocate a newer error sequence.
        snapshot
            .links
            .set_log_status(None, Some("服务日志磁盘已满".into()));
        assert_eq!(
            Summary::from_snapshot(&snapshot).last_error.as_deref(),
            Some("服务日志磁盘已满")
        );
        snapshot.links.set_log_status(
            Some(LogAccess::Redacted("miocube.log".into())),
            Some("服务日志磁盘已满".into()),
        );
        let summary = Summary::from_snapshot(&snapshot);
        assert_eq!(summary.log_name.as_deref(), Some("miocube.log"));
        assert_eq!(summary.last_error.as_deref(), Some("服务日志磁盘已满"));
        assert!(
            summary
                .to_clipboard_text()
                .contains("日志未在记录 · 服务日志磁盘已满")
        );
        snapshot
            .links
            .set_log_status(Some(LogAccess::Redacted("next.log".into())), None);
        let summary = Summary::from_snapshot(&snapshot);
        assert_eq!(summary.log_name.as_deref(), Some("next.log"));
        assert_eq!(summary.log_notice, None);
        assert_eq!(summary.last_error.as_deref(), Some("本地操作失败"));
    }
}

//! Metadata and bounded request/response records for the current clipboard entry.
#[cfg(not(target_arch = "wasm32"))]
use crate::data_stream::CHUNK_BYTES;
use crate::{
    data_stream::DataStream,
    service_policy::{Service, ServiceAccess},
};
use p2panda_core::VerifyingKey;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::time::Duration;

// Keep the deployed dedicated transport and its admission scope. The same
// version negotiation also runs inside the Clipboard member stream.
pub const CLIPBOARD_ALPN: &[u8] = b"miocube/clipboard/2";
pub(crate) const VERSION_V3: &str = "miocube/clipboard/v3";
pub const VERSION_V2: &str = "miocube/clipboard/v2";
pub const VERSION_V1: &str = "miocube/clipboard/v1";
pub const CLIPBOARD_ALPNS: [&[u8]; 4] = [
    VERSION_V3.as_bytes(),
    VERSION_V2.as_bytes(),
    VERSION_V1.as_bytes(),
    CLIPBOARD_ALPN,
];
pub const MAX_TEXT_BYTES: usize = 1024 * 1024;
#[cfg(not(target_arch = "wasm32"))]
pub const MAX_HTML_BYTES: usize = 4 * 1024 * 1024;
#[cfg(not(target_arch = "wasm32"))]
pub const MAX_PNG_BYTES: usize = 16 * 1024 * 1024;
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub const MAX_FILE_MANIFEST_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_FILE_SELECTION_ENTRIES: usize = 10_000;
pub const MAX_FILE_SELECTION_PATH_UTF16: usize = 259;
pub const ENTRY_TTL: Duration = Duration::from_secs(120);
pub const OPERATION_TIMEOUT: Duration = Duration::from_secs(5);
const LEGACY_HELLO_VERSION: u32 = 2;
#[cfg(not(target_arch = "wasm32"))]
/// Maximum time without new verified file progress in a committed paste.
pub const PASTE_IDLE_TIMEOUT: Duration = Duration::from_secs(1_800);
#[cfg(not(target_arch = "wasm32"))]
pub const PASTE_TIMEOUT: Duration = PASTE_IDLE_TIMEOUT;
#[cfg(not(target_arch = "wasm32"))]
pub const PASTE_LEASE_TTL: Duration = Duration::from_secs(120);

/// Consumer backpressure and the Verified receipt have no per-operation
/// recovery timer. The caller supplies the live paste's shared interruption
/// future (including lease, idle, access and channel termination).
#[cfg(not(target_arch = "wasm32"))]
pub async fn await_paste<T>(
    work: impl std::future::Future<Output = Result<T, ClipboardError>>,
    interrupted: impl std::future::Future<Output = ClipboardError>,
) -> Result<T, ClipboardError> {
    tokio::select! {
        biased;
        reason = interrupted => Err(reason),
        result = work => result,
    }
}

// Onboarding writes the link log even when no tracing subscriber is installed.
#[cfg(not(target_arch = "wasm32"))]
#[doc(hidden)]
#[macro_export]
macro_rules! warn_file_failure {
    ($operation:expr, $($field:ident = $value:expr),+ $(,)?) => {{
        tracing::warn!(operation = $operation, $($field = $value,)+ "clipboard_file_failure");
        use $crate::connection_coordinator::connection_diagnostic;
        if connection_diagnostic::link_log_enabled() {
            connection_diagnostic::emit_link(serde_json::json!({
                "event": "clipboard_file_failure", "operation": $operation,
                $(stringify!($field): $value,)+
            }));
        }
    }};
}

#[cfg(not(target_arch = "wasm32"))]
pub use warn_file_failure;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ClipboardCapability {
    pub backend: String,
    pub read: bool,
    pub write: bool,
    pub reason: Option<String>,
    pub formats: Vec<String>,
    pub max_text_bytes: usize,
}
impl ClipboardCapability {
    pub fn available(backend: impl Into<String>) -> Self {
        Self::with_formats(backend, &[Format::PlainUtf8])
    }

    pub fn with_formats(backend: impl Into<String>, formats: &[Format]) -> Self {
        Self {
            backend: backend.into(),
            read: true,
            write: true,
            reason: None,
            formats: formats
                .iter()
                .map(|format| format.media_type().into())
                .collect(),
            max_text_bytes: MAX_TEXT_BYTES,
        }
    }

    pub fn unavailable(backend: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            backend: backend.into(),
            read: false,
            write: false,
            reason: Some(reason.into()),
            formats: Vec::new(),
            max_text_bytes: MAX_TEXT_BYTES,
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, thiserror::Error, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardError {
    #[error("clipboard_disabled")]
    Disabled,
    #[error("clipboard_busy")]
    Busy,
    #[error("clipboard_access_denied")]
    Denied,
    #[error("clipboard_files_access_denied")]
    FilesDenied,
    #[error("clipboard_files_disabled")]
    FilesDisabled,
    #[error("clipboard_source_unavailable")]
    SourceUnavailable,
    #[error("clipboard_platform_unavailable")]
    Unavailable,
    #[error("clipboard_format_unsupported")]
    Unsupported,
    #[error("clipboard_read_failed")]
    Read,
    #[error("clipboard_snapshot_changed")]
    SnapshotChanged,
    #[error("clipboard_entry_gone")]
    Gone,
    #[error("clipboard_write_failed")]
    Write,
    #[error("clipboard_text_too_large")]
    TooLarge,
    #[error("clipboard_representation_too_large")]
    RepresentationTooLarge,
    #[error("clipboard_transport_failed")]
    Transport,
    #[error("clipboard_protocol_failed")]
    Protocol,
    #[error("clipboard_stopped")]
    Stopped,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    PlainUtf8,
    HtmlFragment,
    ImagePng,
    FileSelection,
}

impl Format {
    pub fn media_type(self) -> &'static str {
        match self {
            Self::PlainUtf8 => "text/plain",
            Self::HtmlFragment => "text/html",
            Self::ImagePng => "image/png",
            Self::FileSelection => "application/x-miocube-file-selection",
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn max_body_bytes(self) -> usize {
        match self {
            Self::PlainUtf8 => MAX_TEXT_BYTES,
            Self::HtmlFragment => MAX_HTML_BYTES + 8,
            Self::ImagePng => MAX_PNG_BYTES,
            Self::FileSelection => MAX_FILE_MANIFEST_BYTES,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct FileSelectionEntry {
    /// Relative Windows-style path using `\` separators (e.g. `docs` or `docs\readme.txt`).
    pub path: String,
    pub directory: bool,
    pub size: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct FileSelectionManifest {
    pub entries: Vec<FileSelectionEntry>,
}

impl FileSelectionManifest {
    pub fn validate(&self) -> Result<(), ClipboardError> {
        if self.entries.is_empty() {
            return Err(ClipboardError::Protocol);
        }
        if self.entries.len() > MAX_FILE_SELECTION_ENTRIES {
            return Err(ClipboardError::RepresentationTooLarge);
        }
        let mut seen = std::collections::HashSet::with_capacity(self.entries.len());
        let mut directories = std::collections::HashSet::new();
        for entry in &self.entries {
            if !is_valid_relative_selection_path(&entry.path) {
                return Err(ClipboardError::Protocol);
            }
            if entry.directory && entry.size != 0 {
                return Err(ClipboardError::Protocol);
            }
            // Windows ordinal comparison uppercases individual UTF-16 code units.
            let folded: String = entry
                .path
                .chars()
                .map(|ch| {
                    if ch > '\u{FFFF}' {
                        return ch;
                    }
                    let mut uppercase = ch.to_uppercase();
                    let first = uppercase.next().unwrap();
                    if first <= '\u{FFFF}' && uppercase.next().is_none() {
                        first
                    } else {
                        ch
                    }
                })
                .collect();
            if !seen.insert(folded.clone()) {
                return Err(ClipboardError::Protocol);
            }
            if let Some((parent, _)) = folded.rsplit_once('\\')
                && !directories.contains(parent)
            {
                return Err(ClipboardError::Protocol);
            }
            if entry.directory {
                directories.insert(folded);
            }
        }
        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn to_wire(&self) -> Result<Vec<u8>, ClipboardError> {
        self.validate()?;
        let bytes = serde_json::to_vec(self).map_err(|_| ClipboardError::Protocol)?;
        if bytes.len() > MAX_FILE_MANIFEST_BYTES {
            return Err(ClipboardError::RepresentationTooLarge);
        }
        Ok(bytes)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn from_wire(bytes: &[u8]) -> Result<Self, ClipboardError> {
        if bytes.len() > MAX_FILE_MANIFEST_BYTES {
            return Err(ClipboardError::RepresentationTooLarge);
        }
        let manifest: Self = serde_json::from_slice(bytes).map_err(|_| ClipboardError::Protocol)?;
        manifest.validate()?;
        Ok(manifest)
    }
}

fn is_valid_relative_selection_path(path: &str) -> bool {
    if path.is_empty()
        || path.contains('/')
        || path.starts_with('\\')
        || path.ends_with('\\')
        || path.encode_utf16().count() > MAX_FILE_SELECTION_PATH_UTF16
    {
        return false;
    }
    for component in path.split('\\') {
        if !crate::file_transfer::is_windows_component(component) {
            return false;
        }
    }
    true
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct EntryVersion {
    pub instance: u64,
    pub generation: u64,
}

// The source is supplied by the authenticated transport. It is not on the wire.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EntryRef {
    pub source: VerifyingKey,
    pub version: EntryVersion,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Offer {
    pub entry: EntryVersion,
    pub formats: Vec<Format>,
    pub remaining_ms: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HostRevision(pub u64);

#[cfg(not(target_arch = "wasm32"))]
pub struct LocalCurrent {
    source: VerifyingKey,
    instance: u64,
    generation: u64,
    backing: Option<(HostRevision, Vec<Format>, std::time::Instant)>,
}
#[cfg(not(target_arch = "wasm32"))]
impl LocalCurrent {
    pub fn new(source: VerifyingKey, instance: u64) -> Self {
        Self {
            source,
            instance,
            generation: 0,
            backing: None,
        }
    }

    pub fn publish(
        &mut self,
        revision: HostRevision,
        formats: Vec<Format>,
        now: std::time::Instant,
    ) -> Option<EntryRef> {
        self.generation = self
            .generation
            .checked_add(1)
            .expect("clipboard generation exhausted");
        self.backing = (!formats.is_empty()).then_some((revision, formats, now + ENTRY_TTL));
        self.backing.as_ref().map(|_| self.key())
    }

    pub fn source(&self) -> VerifyingKey {
        self.source
    }

    pub fn retire(&mut self) {
        self.backing = None;
    }

    fn key(&self) -> EntryRef {
        EntryRef {
            source: self.source,
            version: EntryVersion {
                instance: self.instance,
                generation: self.generation,
            },
        }
    }

    pub fn backing(&self, key: EntryRef, now: std::time::Instant) -> Option<HostRevision> {
        let (revision, _, deadline) = self.backing.as_ref()?;
        (key == self.key() && now < *deadline).then_some(*revision)
    }

    pub fn advertises(&self, format: Format) -> bool {
        self.backing
            .as_ref()
            .is_some_and(|(_, formats, _)| formats.contains(&format))
    }

    pub fn offer(&self, now: std::time::Instant) -> Option<Offer> {
        let (_, formats, deadline) = self.backing.as_ref()?;
        let remaining = deadline.saturating_duration_since(now).as_millis() as u64;
        (remaining > 0).then(|| Offer {
            entry: self.key().version,
            formats: formats.clone(),
            remaining_ms: remaining,
        })
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ClipboardStatus {
    pub capability: ClipboardCapability,
    pub enabled: bool,
    #[serde(default)]
    pub current_formats: Vec<Format>,
    pub announced: u64,
    pub received: u64,
    pub installed: u64,
    pub served: u64,
    pub body_bytes: u64,
    pub rendered: u64,
    pub failed: u64,
    #[serde(default)]
    pub paste_rate_bytes_per_sec: u64,
    #[serde(default)]
    pub paste_active: bool,
    #[serde(default)]
    pub last_error: Option<String>,
}
impl ClipboardStatus {
    pub fn new(capability: ClipboardCapability) -> Self {
        Self {
            capability,
            enabled: false,
            current_formats: Vec::new(),
            announced: 0,
            received: 0,
            installed: 0,
            served: 0,
            body_bytes: 0,
            rendered: 0,
            failed: 0,
            paste_rate_bytes_per_sec: 0,
            paste_active: false,
            last_error: None,
        }
    }
}

/// Sanitizes clipboard error strings before storing them in `ClipboardStatus.last_error`
/// or displaying them in diagnostics. Strips control characters, invite URLs, secret-like
/// key/value tokens, and local absolute paths.
pub fn sanitize_clipboard_error(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len().min(240));
    let mut pending_space = false;
    for token in raw.split_whitespace() {
        let lower = token.to_ascii_lowercase();
        let redacted = if lower.contains("miocube://")
            || lower.starts_with("token=")
            || lower.starts_with("secret=")
            || lower.starts_with("bearer=")
            || lower.contains("ticket=")
            || lower.contains("invite/")
        {
            "[已隐藏凭据]"
        } else if looks_like_local_path(token) {
            "[本地路径]"
        } else {
            token
        };
        if pending_space && !cleaned.is_empty() {
            cleaned.push(' ');
        }
        pending_space = true;
        for ch in redacted.chars() {
            if !ch.is_control() {
                cleaned.push(ch);
            }
        }
    }
    const MAX_CHARS: usize = 200;
    if cleaned.chars().count() > MAX_CHARS {
        let mut truncated: String = cleaned.chars().take(MAX_CHARS).collect();
        truncated.push('…');
        truncated
    } else {
        cleaned
    }
}

fn looks_like_local_path(token: &str) -> bool {
    let trimmed = token.trim_matches(|c: char| matches!(c, '"' | '\'' | '(' | ')' | ',' | ';'));
    let bytes = trimmed.as_bytes();
    // Windows drive path (C:\... or C:/...) or UNC path (\\server\...)
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
    {
        return true;
    }
    if trimmed.starts_with("\\\\") && trimmed.len() > 2 {
        return true;
    }
    // POSIX absolute path (/home/..., /tmp/..., /Users/..., /var/..., /etc/...)
    if trimmed.starts_with('/')
        && trimmed.len() > 1
        && trimmed[1..].contains('/')
        && !trimmed.starts_with("//")
    {
        return true;
    }
    false
}

impl ClipboardError {
    pub fn diagnostic_summary(self) -> &'static str {
        match self {
            Self::Disabled => "剪贴板接力未启用",
            Self::Busy => "剪贴板接力繁忙，请重试",
            Self::Denied => "剪贴板权限已撤销或未授权",
            Self::FilesDenied => "文件传输权限已撤销或未授权，已停止粘贴文件",
            Self::FilesDisabled => "源端未启用文件传输服务，无法拉取剪贴板文件",
            Self::SourceUnavailable => "源端文件不可读或已变更，无法完成粘贴",
            Self::Unavailable => "当前桌面会话不支持剪贴板接力",
            Self::Unsupported => "当前平台不支持按需剪贴板接力",
            Self::Read => "读取本地剪贴板失败",
            Self::SnapshotChanged => "剪贴板内容已更新",
            Self::Gone => "剪贴板条目已失效或已过期",
            Self::Write => "写入系统剪贴板失败",
            Self::TooLarge => "剪贴板文本超过大小上限",
            Self::RepresentationTooLarge => "剪贴板内容超过大小上限",
            Self::Transport => "剪贴板传输中断或超时",
            Self::Protocol => "剪贴板协议数据无效",
            Self::Stopped => "剪贴板接力已停止",
        }
    }
}

/// The effective local provider ACL. Enabled host capability is checked separately.
pub fn permitted(access: &ServiceAccess, peer: VerifyingKey) -> bool {
    access.permits_service(Service::Clipboard, peer)
}

#[derive(Serialize, Deserialize)]
pub struct Hello {
    version: u32,
    // The deployed hello used version 2 for both rich and text-only peers.
    #[serde(default)]
    multi_format: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    protocols: Vec<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WireVersion {
    Text,
    Rich,
    Files,
}

impl WireVersion {
    pub fn supports(self, format: Format) -> bool {
        match self {
            Self::Text => format == Format::PlainUtf8,
            Self::Rich => format != Format::FileSelection,
            Self::Files => true,
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn limited_by(self, transport: Self) -> Self {
        match (self, transport) {
            (Self::Text, _) | (_, Self::Text) => Self::Text,
            (Self::Rich, _) | (_, Self::Rich) => Self::Rich,
            _ => Self::Files,
        }
    }

    pub fn negotiate(hello: &Hello) -> Self {
        if hello.version == 1 {
            Self::Text
        } else if hello.protocols.iter().any(|name| name == VERSION_V3) {
            Self::Files
        } else if hello.protocols.iter().any(|name| name == VERSION_V2)
            || hello.protocols.is_empty() && hello.multi_format
        {
            Self::Rich
        } else {
            Self::Text
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Reply {
    Ready {
        formats: Vec<Format>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        protocol: Option<String>,
    },
    Observed,
    Current {
        offer: Option<Offer>,
    },
    Data {
        format: Format,
        length: usize,
    },
    FileStream {
        size: u64,
    },
    PasteLease {
        paste_id: String,
        expires_ms: u64,
    },
    PasteEnded,
    SelectionVisible,
    Unavailable {
        reason: ClipboardError,
    },
}
#[cfg(not(target_arch = "wasm32"))]
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileReceipt {
    Verified,
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Serialize, Deserialize)]
pub struct ClipboardFileOpen {
    #[serde(flatten)]
    pub channel: crate::forwarding::ChannelRequest,
    pub entry: EntryVersion,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paste_id: Option<String>,
    pub index: u32,
    #[serde(default)]
    pub offset: u64,
}

impl From<ClipboardError> for Reply {
    fn from(reason: ClipboardError) -> Self {
        Self::Unavailable { reason }
    }
}

#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    Changed { entry: EntryVersion },
    Current,
    Fetch { entry: EntryVersion, format: Format },
    BeginPaste { entry: EntryVersion },
    RenewPaste { paste_id: String },
    EndPaste { paste_id: String },
    CheckSelection { entry: EntryVersion },
}

pub async fn read_hello(stream: &mut DataStream) -> Result<Hello, ClipboardError> {
    let hello: Hello = receive(stream).await?;
    if !matches!(hello.version, 1 | LEGACY_HELLO_VERSION) {
        return Err(ClipboardError::Protocol);
    }
    Ok(hello)
}

pub async fn write_ready(
    stream: &mut DataStream,
    authority: Result<(), ClipboardError>,
    formats: &[Format],
    version: WireVersion,
) -> Result<(), ClipboardError> {
    let reply = match authority {
        Ok(()) => Reply::Ready {
            formats: formats
                .iter()
                .copied()
                .filter(|f| version.supports(*f))
                .collect(),
            protocol: (version == WireVersion::Files).then(|| VERSION_V3.into()),
        },
        Err(reason) => reason.into(),
    };
    send(stream, &reply).await?;
    authority
}

#[cfg(not(target_arch = "wasm32"))]
pub async fn open(
    stream: &mut DataStream,
    transport: WireVersion,
) -> Result<WireVersion, ClipboardError> {
    send(
        stream,
        &Hello {
            version: if transport == WireVersion::Text {
                1
            } else {
                LEGACY_HELLO_VERSION
            },
            multi_format: transport != WireVersion::Text,
            protocols: if transport == WireVersion::Files {
                [VERSION_V3, VERSION_V2, VERSION_V1]
                    .map(str::to_owned)
                    .to_vec()
            } else {
                Vec::new()
            },
        },
    )
    .await?;
    match receive(stream).await? {
        Reply::Ready { formats, protocol } => {
            ready_version(transport, &formats, protocol.as_deref())
        }
        Reply::Unavailable { reason } => Err(reason),
        _ => Err(ClipboardError::Protocol),
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn ready_version(
    transport: WireVersion,
    formats: &[Format],
    protocol: Option<&str>,
) -> Result<WireVersion, ClipboardError> {
    if formats.is_empty() || formats.iter().any(|format| !transport.supports(*format)) {
        return Err(ClipboardError::Protocol);
    }
    let version = match protocol {
        Some(VERSION_V3) => Ok(WireVersion::Files),
        None if formats.iter().all(|format| *format == Format::PlainUtf8) => Ok(WireVersion::Text),
        None if formats
            .iter()
            .all(|format| WireVersion::Rich.supports(*format)) =>
        {
            Ok(WireVersion::Rich)
        }
        _ => Err(ClipboardError::Protocol),
    }?;
    if version.limited_by(transport) != version {
        return Err(ClipboardError::Protocol);
    }
    Ok(version)
}

pub async fn send(stream: &mut DataStream, record: &impl Serialize) -> Result<(), ClipboardError> {
    stream
        .write_control(record)
        .await
        .map_err(|_| ClipboardError::Transport)
}

pub async fn receive<T: DeserializeOwned>(stream: &mut DataStream) -> Result<T, ClipboardError> {
    stream.read_control().await.map_err(|err| {
        if err.kind() == std::io::ErrorKind::InvalidData {
            ClipboardError::Protocol
        } else {
            ClipboardError::Transport
        }
    })
}

#[cfg(not(target_arch = "wasm32"))]
pub async fn expect_end(stream: &mut DataStream) -> Result<(), ClipboardError> {
    match stream.read_chunk_or_end().await {
        Ok(None) => Ok(()),
        Ok(Some(_)) => Err(ClipboardError::Protocol),
        Err(_) => Err(ClipboardError::Transport),
    }
}

pub fn validate_text(text: &str) -> Result<(), ClipboardError> {
    if text.len() > MAX_TEXT_BYTES {
        return Err(ClipboardError::TooLarge);
    }
    if text.contains('\0') {
        return Err(ClipboardError::Protocol);
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
pub async fn write_body(
    stream: &mut DataStream,
    format: Format,
    bytes: &[u8],
    mut sent: impl FnMut(usize),
) -> Result<(), ClipboardError> {
    send(
        stream,
        &Reply::Data {
            format,
            length: bytes.len(),
        },
    )
    .await?;
    for chunk in bytes.chunks(CHUNK_BYTES) {
        stream
            .write_chunk(chunk)
            .await
            .map_err(|_| ClipboardError::Transport)?;
        sent(chunk.len());
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
pub async fn read_body(
    stream: &mut DataStream,
    expected: Format,
) -> Result<Vec<u8>, ClipboardError> {
    let length = match receive(stream).await? {
        Reply::Data { format, length } if format == expected => {
            if length > format.max_body_bytes() {
                return Err(format.size_error());
            }
            length
        }
        Reply::Unavailable { reason } => return Err(reason),
        _ => return Err(ClipboardError::Protocol),
    };
    let mut bytes = Vec::with_capacity(length);
    while bytes.len() < length {
        let chunk = stream
            .read_chunk()
            .await
            .map_err(|_| ClipboardError::Transport)?;
        if chunk.is_empty() || chunk.len() > length - bytes.len() {
            return Err(ClipboardError::Protocol);
        }
        bytes.extend(chunk);
    }
    expect_end(stream).await?;
    expected.validate_body(&bytes)?;
    Ok(bytes)
}

#[cfg(not(target_arch = "wasm32"))]
impl Format {
    fn size_error(self) -> ClipboardError {
        match self {
            Self::PlainUtf8 => ClipboardError::TooLarge,
            _ => ClipboardError::RepresentationTooLarge,
        }
    }

    pub fn validate_body(self, bytes: &[u8]) -> Result<(), ClipboardError> {
        if bytes.len() > self.max_body_bytes() {
            return Err(self.size_error());
        }
        match self {
            Self::PlainUtf8 => {
                validate_text(std::str::from_utf8(bytes).map_err(|_| ClipboardError::Protocol)?)
            }
            Self::HtmlFragment => HtmlFragment::from_wire(bytes).map(drop),
            Self::ImagePng if png_length(bytes)? == bytes.len() => Ok(()),
            Self::ImagePng => Err(ClipboardError::Protocol),
            Self::FileSelection => FileSelectionManifest::from_wire(bytes).map(drop),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub struct HtmlFragment<'a> {
    pub context: &'a str,
    pub start: usize,
    pub end: usize,
}

#[cfg(not(target_arch = "wasm32"))]
impl<'a> HtmlFragment<'a> {
    pub fn new(context: &'a [u8], start: usize, end: usize) -> Result<Self, ClipboardError> {
        if context.len() > MAX_HTML_BYTES {
            return Err(ClipboardError::RepresentationTooLarge);
        }
        let context = std::str::from_utf8(context).map_err(|_| ClipboardError::Protocol)?;
        if context.get(start..end).is_none() || context.contains('\0') {
            return Err(ClipboardError::Protocol);
        }
        Ok(Self {
            context,
            start,
            end,
        })
    }

    pub fn from_wire(bytes: &'a [u8]) -> Result<Self, ClipboardError> {
        let (offsets, context) = bytes
            .split_first_chunk::<8>()
            .ok_or(ClipboardError::Protocol)?;
        let start = u32::from_be_bytes(offsets[..4].try_into().unwrap()) as usize;
        let end = u32::from_be_bytes(offsets[4..].try_into().unwrap()) as usize;
        Self::new(context, start, end)
    }

    #[cfg(any(target_os = "windows", test, feature = "miocube-test-hooks"))]
    pub fn to_wire(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(8 + self.context.len());
        bytes.extend_from_slice(&(self.start as u32).to_be_bytes());
        bytes.extend_from_slice(&(self.end as u32).to_be_bytes());
        bytes.extend_from_slice(self.context.as_bytes());
        bytes
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub fn image_dimensions(width: u32, height: u32) -> Result<(), ClipboardError> {
    if width == 0 || height == 0 {
        return Err(ClipboardError::Protocol);
    }
    if u64::from(width) * u64::from(height) > 16 * 1024 * 1024 {
        return Err(ClipboardError::RepresentationTooLarge);
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
pub fn png_dimensions(bytes: &[u8]) -> Result<(u32, u32), ClipboardError> {
    const HEADER: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR";
    let header = bytes.get(..33).ok_or(ClipboardError::Protocol)?;
    if !header.starts_with(HEADER) {
        return Err(ClipboardError::Protocol);
    }
    let width = u32::from_be_bytes(header[16..20].try_into().unwrap());
    let height = u32::from_be_bytes(header[20..24].try_into().unwrap());
    image_dimensions(width, height)?;
    Ok((width, height))
}

#[cfg(not(target_arch = "wasm32"))]
pub fn png_length(bytes: &[u8]) -> Result<usize, ClipboardError> {
    png_dimensions(bytes)?;
    let mut offset = 33;
    let mut image_data = false;
    while let Some(header) = bytes
        .get(offset..)
        .and_then(|bytes| bytes.first_chunk::<8>())
    {
        let length = u32::from_be_bytes(header[..4].try_into().unwrap()) as usize;
        let end = offset
            .checked_add(12)
            .and_then(|end| end.checked_add(length))
            .ok_or(ClipboardError::Protocol)?;
        if end > bytes.len() {
            return Err(ClipboardError::Protocol);
        }
        match &header[4..] {
            b"IDAT" => image_data = true,
            b"IEND" if image_data && length == 0 => return Ok(end),
            b"IEND" | b"IHDR" => return Err(ClipboardError::Protocol),
            _ => {}
        }
        offset = end;
    }
    Err(ClipboardError::Protocol)
}
#[cfg(all(test, not(target_arch = "wasm32")))]
mod current_tests {
    use super::*;

    #[test]
    fn windows_component_checks_preserve_the_selection_budget() {
        for name in ["COM0.txt", "COM1.txt", "lpt².doc", "a ", "a."] {
            assert!(!is_valid_relative_selection_path(name));
            assert!(crate::file_transfer::is_basename(name));
        }
        assert!(is_valid_relative_selection_path("文档.txt"));
        assert!(!is_valid_relative_selection_path(
            &"a".repeat(MAX_FILE_SELECTION_PATH_UTF16 + 1)
        ));
    }

    #[tokio::test]
    async fn paste_interruption_wins_even_with_a_buffered_chunk() {
        let result = await_paste(async { Ok(b'B') }, async { ClipboardError::FilesDenied }).await;
        assert_eq!(result, Err(ClipboardError::FilesDenied));
        assert_eq!(
            await_paste(async { Ok(b'B') }, std::future::pending()).await,
            Ok(b'B')
        );
    }

    #[test]
    fn ready_cannot_exceed_the_requested_version_or_formats() {
        use Format::{FileSelection, HtmlFragment, PlainUtf8};
        assert_eq!(
            ready_version(WireVersion::Text, &[PlainUtf8], None),
            Ok(WireVersion::Text)
        );
        assert_eq!(
            ready_version(WireVersion::Text, &[PlainUtf8, HtmlFragment], None),
            Err(ClipboardError::Protocol)
        );
        assert_eq!(
            ready_version(WireVersion::Text, &[PlainUtf8], Some(VERSION_V3)),
            Err(ClipboardError::Protocol)
        );
        assert_eq!(
            ready_version(WireVersion::Rich, &[PlainUtf8], Some(VERSION_V3)),
            Err(ClipboardError::Protocol)
        );
        assert_eq!(
            ready_version(WireVersion::Rich, &[FileSelection], None),
            Err(ClipboardError::Protocol)
        );
        assert_eq!(
            ready_version(WireVersion::Files, &[FileSelection], Some(VERSION_V3)),
            Ok(WireVersion::Files)
        );
    }

    async fn decode(format: Format, records: &[&[u8]]) -> Result<Vec<u8>, ClipboardError> {
        use tokio::io::AsyncWriteExt;
        let (mut reader, _, mut writer) = DataStream::local(4096);
        for frame in records {
            writer
                .write_all(&(frame.len() as u32).to_be_bytes())
                .await
                .unwrap();
            writer.write_all(frame).await.unwrap();
        }
        writer.shutdown().await.unwrap();
        read_body(&mut reader, format).await
    }

    #[tokio::test]
    async fn response_framing_distinguishes_empty_missing_and_malformed_values() {
        let empty = br#"{"type":"data","format":"plain_utf8","length":0}"#;
        let one = br#"{"type":"data","format":"plain_utf8","length":1}"#;
        let gone = br#"{"type":"unavailable","reason":"gone"}"#;
        let format = Format::PlainUtf8;
        assert!(decode(format, &[empty]).await.unwrap().is_empty());
        assert_eq!(decode(format, &[gone]).await, Err(ClipboardError::Gone));
        assert!(decode(format, &[one]).await.is_err());
        assert_eq!(
            decode(format, &[one, b"ab"]).await,
            Err(ClipboardError::Protocol)
        );
        assert_eq!(
            decode(format, &[one, b"\x00"]).await,
            Err(ClipboardError::Protocol)
        );
        assert_eq!(
            decode(format, &[one, b"\xff"]).await,
            Err(ClipboardError::Protocol)
        );
        assert_eq!(
            decode(format, &[empty, b"extra"]).await,
            Err(ClipboardError::Protocol)
        );
    }

    #[tokio::test]
    async fn clipboard_v3_negotiates_file_selection_without_exposing_it_to_v2_or_v1() {
        use tokio::io::AsyncReadExt;
        // Deployed legacy peers had no protocols field; rich peers set multi_format.
        let v1: Hello = serde_json::from_str(r#"{"version":1}"#).unwrap();
        let historical_text: Hello = serde_json::from_str(r#"{"version":2}"#).unwrap();
        let v2: Hello = serde_json::from_str(r#"{"version":2,"multi_format":true}"#).unwrap();
        let v3: Hello = serde_json::from_value(serde_json::json!({
            "version": 2, "multi_format": true,
            "protocols": [VERSION_V3, VERSION_V2, VERSION_V1],
        }))
        .unwrap();
        assert_eq!(
            CLIPBOARD_ALPNS[..3],
            [
                VERSION_V3.as_bytes(),
                VERSION_V2.as_bytes(),
                VERSION_V1.as_bytes()
            ]
        );
        let formats = [
            Format::FileSelection,
            Format::PlainUtf8,
            Format::HtmlFragment,
            Format::ImagePng,
        ];
        for (hello, transport, expected, versions) in [
            (&v1, WireVersion::Files, WireVersion::Text, &formats[1..2]),
            (
                &historical_text,
                WireVersion::Files,
                WireVersion::Text,
                &formats[1..2],
            ),
            (&v2, WireVersion::Files, WireVersion::Rich, &formats[1..]),
            (&v3, WireVersion::Rich, WireVersion::Rich, &formats[1..]),
            (&v3, WireVersion::Files, WireVersion::Files, &formats[..]),
        ] {
            let version = WireVersion::negotiate(hello).limited_by(transport);
            assert_eq!(version, expected);
            let (mut endpoint, mut transcript, _) = DataStream::local(4096);
            write_ready(&mut endpoint, Ok(()), &formats, version)
                .await
                .unwrap();
            let length = transcript.read_u32().await.unwrap() as usize;
            let mut record = vec![0; length];
            transcript.read_exact(&mut record).await.unwrap();
            let Reply::Ready { formats, protocol } = serde_json::from_slice(&record).unwrap()
            else {
                panic!("expected Ready");
            };
            assert_eq!(formats, versions);
            assert_eq!(
                protocol.as_deref(),
                (version == WireVersion::Files).then_some(VERSION_V3)
            );
            if version != WireVersion::Files {
                assert!(
                    !record
                        .windows(b"file_selection".len())
                        .any(|part| part == b"file_selection")
                );
            }
        }
    }

    #[tokio::test]
    async fn rich_bodies_require_the_requested_format_and_a_valid_representation() {
        let context = "<b>中🙂</b>";
        let mut body = [0_u32.to_be_bytes(), (context.len() as u32).to_be_bytes()].concat();
        body.extend_from_slice(context.as_bytes());
        let header = format!(
            r#"{{"type":"data","format":"html_fragment","length":{}}}"#,
            body.len()
        );
        let records = [header.as_bytes(), &body];
        assert_eq!(decode(Format::HtmlFragment, &records).await.unwrap(), body);
        assert_eq!(
            decode(Format::PlainUtf8, &records).await,
            Err(ClipboardError::Protocol)
        );
        body[3] = 4; // In the first multi-byte character after <b>.
        assert_eq!(
            decode(Format::HtmlFragment, &[header.as_bytes(), &body]).await,
            Err(ClipboardError::Protocol)
        );

        let oversized = br#"{"type":"data","format":"image_png","length":16777217}"#;
        assert_eq!(
            decode(Format::ImagePng, &[oversized]).await,
            Err(ClipboardError::RepresentationTooLarge)
        );
    }

    #[test]
    fn replacement_and_expiry_retire_the_original_entry_even_for_equal_formats() {
        let source = p2panda_core::SigningKey::generate().verifying_key();
        let now = std::time::Instant::now();
        let mut current = LocalCurrent::new(source, 17);
        let first = current
            .publish(
                HostRevision(4),
                vec![Format::PlainUtf8, Format::HtmlFragment],
                now,
            )
            .unwrap();
        let second = current
            .publish(
                HostRevision(5),
                vec![Format::PlainUtf8, Format::HtmlFragment],
                now,
            )
            .unwrap();
        assert_ne!(first, second);
        assert!(current.backing(first, now).is_none());
        assert_eq!(current.backing(second, now), Some(HostRevision(5)));
        assert_eq!(
            current.offer(now).unwrap().formats,
            [Format::PlainUtf8, Format::HtmlFragment]
        );
        assert!(current.offer(now + ENTRY_TTL).is_none());
    }

    #[test]
    fn file_selection_manifest_validates_tree_order_empty_dirs_and_rejects_unsafe_paths() {
        let valid = FileSelectionManifest {
            entries: vec![
                FileSelectionEntry {
                    path: "docs".into(),
                    directory: true,
                    size: 0,
                },
                FileSelectionEntry {
                    path: "docs\\empty".into(),
                    directory: true,
                    size: 0,
                },
                FileSelectionEntry {
                    path: "docs\\readme.txt".into(),
                    directory: false,
                    size: 42,
                },
            ],
        };
        let encoded = valid.to_wire().unwrap();
        assert_eq!(FileSelectionManifest::from_wire(&encoded).unwrap(), valid);

        for bad in [
            FileSelectionManifest { entries: vec![] },
            FileSelectionManifest {
                entries: vec![FileSelectionEntry {
                    path: "..\\secret.txt".into(),
                    directory: false,
                    size: 1,
                }],
            },
            FileSelectionManifest {
                entries: vec![FileSelectionEntry {
                    path: "C:\\Windows\\win.ini".into(),
                    directory: false,
                    size: 1,
                }],
            },
            FileSelectionManifest {
                entries: vec![FileSelectionEntry {
                    path: "docs/forward.txt".into(),
                    directory: false,
                    size: 1,
                }],
            },
            FileSelectionManifest {
                entries: vec![FileSelectionEntry {
                    path: "CON.txt".into(),
                    directory: false,
                    size: 1,
                }],
            },
            FileSelectionManifest {
                entries: vec![FileSelectionEntry {
                    path: "missing_parent\\child.txt".into(),
                    directory: false,
                    size: 1,
                }],
            },
            FileSelectionManifest {
                entries: vec![
                    FileSelectionEntry {
                        path: "Dup.txt".into(),
                        directory: false,
                        size: 1,
                    },
                    FileSelectionEntry {
                        path: "dup.txt".into(),
                        directory: false,
                        size: 2,
                    },
                ],
            },
            FileSelectionManifest {
                entries: vec![FileSelectionEntry {
                    path: "dir".into(),
                    directory: true,
                    size: 10,
                }],
            },
        ] {
            assert_eq!(bad.validate(), Err(ClipboardError::Protocol));
        }
    }

    #[test]
    fn file_selection_manifest_keeps_supplementary_and_expanding_names_distinct() {
        let manifest = FileSelectionManifest {
            entries: ["𐐀.txt", "𐐨.txt", "ß.txt", "ss.txt"]
                .into_iter()
                .map(|path| FileSelectionEntry {
                    path: path.into(),
                    directory: false,
                    size: 1,
                })
                .collect(),
        };
        assert_eq!(manifest.validate(), Ok(()));
    }

    #[test]
    fn sanitize_clipboard_error_redacts_invites_tokens_and_local_paths() {
        let raw = "failed opening C:\\Users\\Alice\\secret.txt with miocube://invite/SECRET123 and /home/alice/file.bin\n\tok";
        let sanitized = sanitize_clipboard_error(raw);
        assert!(!sanitized.contains("SECRET123"));
        assert!(!sanitized.contains("Alice"));
        assert!(!sanitized.contains("/home/alice"));
        assert!(sanitized.contains("[本地路径]"));
        assert!(sanitized.contains("[已隐藏凭据]"));
        assert!(!sanitized.contains('\n'));
    }
}

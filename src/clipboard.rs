//! Metadata and bounded request/response records for the current clipboard entry.
use crate::{
    data_stream::{CHUNK_BYTES, DataStream},
    service_policy::{Service, ServiceAccess},
};
use p2panda_core::VerifyingKey;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::time::Duration;

pub const CLIPBOARD_ALPN: &[u8] = b"miopunch/clipboard/2";
pub const MAX_TEXT_BYTES: usize = 1024 * 1024;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) const MAX_HTML_BYTES: usize = 4 * 1024 * 1024;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) const MAX_PNG_BYTES: usize = 16 * 1024 * 1024;
pub const ENTRY_TTL: Duration = Duration::from_secs(120);
pub(crate) const OPERATION_TIMEOUT: Duration = Duration::from_secs(5);
const PROTOCOL_VERSION: u32 = 2;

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

    pub(crate) fn with_formats(backend: impl Into<String>, formats: &[Format]) -> Self {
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

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    PlainUtf8,
    HtmlFragment,
    ImagePng,
}

impl Format {
    fn media_type(self) -> &'static str {
        match self {
            Self::PlainUtf8 => "text/plain",
            Self::HtmlFragment => "text/html",
            Self::ImagePng => "image/png",
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn max_body_bytes(self) -> usize {
        match self {
            Self::PlainUtf8 => MAX_TEXT_BYTES,
            Self::HtmlFragment => MAX_HTML_BYTES + 8,
            Self::ImagePng => MAX_PNG_BYTES,
        }
    }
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
pub(crate) struct Offer {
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

    pub(crate) fn source(&self) -> VerifyingKey {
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

    pub(crate) fn advertises(&self, format: Format) -> bool {
        self.backing
            .as_ref()
            .is_some_and(|(_, formats, _)| formats.contains(&format))
    }

    pub(crate) fn offer(&self, now: std::time::Instant) -> Option<Offer> {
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
    pub announced: u64,
    pub received: u64,
    pub installed: u64,
    pub served: u64,
    pub body_bytes: u64,
    pub rendered: u64,
    pub failed: u64,
}
impl ClipboardStatus {
    pub(crate) fn new(capability: ClipboardCapability) -> Self {
        Self {
            capability,
            enabled: false,
            announced: 0,
            received: 0,
            installed: 0,
            served: 0,
            body_bytes: 0,
            rendered: 0,
            failed: 0,
        }
    }
}

/// The effective local provider ACL. Enabled host capability is checked separately.
pub fn permitted(access: &ServiceAccess, peer: VerifyingKey) -> bool {
    access.permits_service(Service::Clipboard, peer)
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Hello {
    version: u32,
    // Absence identifies a text-only version 2 peer.
    #[serde(default)]
    pub multi_format: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum Reply {
    Ready { formats: Vec<Format> },
    Observed,
    Current { offer: Option<Offer> },
    Data { format: Format, length: usize },
    Unavailable { reason: ClipboardError },
}
impl From<ClipboardError> for Reply {
    fn from(reason: ClipboardError) -> Self {
        Self::Unavailable { reason }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum Request {
    Changed { entry: EntryVersion },
    Current,
    Fetch { entry: EntryVersion, format: Format },
}

pub(crate) async fn read_hello(stream: &mut DataStream) -> Result<Hello, ClipboardError> {
    let hello: Hello = receive(stream).await?;
    if hello.version != PROTOCOL_VERSION {
        return Err(ClipboardError::Protocol);
    }
    Ok(hello)
}

pub(crate) async fn write_ready(
    stream: &mut DataStream,
    authority: Result<(), ClipboardError>,
    formats: &[Format],
) -> Result<(), ClipboardError> {
    let reply = match authority {
        Ok(()) => Reply::Ready {
            formats: formats.to_vec(),
        },
        Err(reason) => reason.into(),
    };
    send(stream, &reply).await?;
    authority
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) async fn open(stream: &mut DataStream) -> Result<(), ClipboardError> {
    send(
        stream,
        &Hello {
            version: PROTOCOL_VERSION,
            multi_format: true,
        },
    )
    .await?;
    match receive(stream).await? {
        Reply::Ready { formats } if !formats.is_empty() => Ok(()),
        Reply::Unavailable { reason } => Err(reason),
        _ => Err(ClipboardError::Protocol),
    }
}

pub(crate) async fn send(
    stream: &mut DataStream,
    record: &impl Serialize,
) -> Result<(), ClipboardError> {
    stream
        .write_control(record)
        .await
        .map_err(|_| ClipboardError::Transport)
}

pub(crate) async fn receive<T: DeserializeOwned>(
    stream: &mut DataStream,
) -> Result<T, ClipboardError> {
    stream.read_control().await.map_err(|err| {
        if err.kind() == std::io::ErrorKind::InvalidData {
            ClipboardError::Protocol
        } else {
            ClipboardError::Transport
        }
    })
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) async fn expect_end(stream: &mut DataStream) -> Result<(), ClipboardError> {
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
pub(crate) async fn write_body(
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
pub(crate) async fn read_body(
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

    pub(crate) fn validate_body(self, bytes: &[u8]) -> Result<(), ClipboardError> {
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
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct HtmlFragment<'a> {
    pub context: &'a str,
    pub start: usize,
    pub end: usize,
}

#[cfg(not(target_arch = "wasm32"))]
impl<'a> HtmlFragment<'a> {
    pub(crate) fn new(context: &'a [u8], start: usize, end: usize) -> Result<Self, ClipboardError> {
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

    pub(crate) fn from_wire(bytes: &'a [u8]) -> Result<Self, ClipboardError> {
        let (offsets, context) = bytes
            .split_first_chunk::<8>()
            .ok_or(ClipboardError::Protocol)?;
        let start = u32::from_be_bytes(offsets[..4].try_into().unwrap()) as usize;
        let end = u32::from_be_bytes(offsets[4..].try_into().unwrap()) as usize;
        Self::new(context, start, end)
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn to_wire(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(8 + self.context.len());
        bytes.extend_from_slice(&(self.start as u32).to_be_bytes());
        bytes.extend_from_slice(&(self.end as u32).to_be_bytes());
        bytes.extend_from_slice(self.context.as_bytes());
        bytes
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn image_dimensions(width: u32, height: u32) -> Result<(), ClipboardError> {
    if width == 0 || height == 0 {
        return Err(ClipboardError::Protocol);
    }
    if u64::from(width) * u64::from(height) > 16 * 1024 * 1024 {
        return Err(ClipboardError::RepresentationTooLarge);
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn png_dimensions(bytes: &[u8]) -> Result<(u32, u32), ClipboardError> {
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
pub(crate) fn png_length(bytes: &[u8]) -> Result<usize, ClipboardError> {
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
}

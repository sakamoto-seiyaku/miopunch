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
        Self {
            backend: backend.into(),
            read: true,
            write: true,
            reason: None,
            formats: vec!["text/plain".into()],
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
    backing: Option<(HostRevision, std::time::Instant)>,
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
        text: bool,
        now: std::time::Instant,
    ) -> Option<EntryRef> {
        self.generation = self
            .generation
            .checked_add(1)
            .expect("clipboard generation exhausted");
        self.backing = text.then_some((revision, now + ENTRY_TTL));
        text.then(|| self.key())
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
        let (revision, deadline) = self.backing?;
        (key == self.key() && now < deadline).then_some(revision)
    }

    pub(crate) fn offer(&self, now: std::time::Instant) -> Option<Offer> {
        let (_, deadline) = self.backing?;
        let remaining = deadline.saturating_duration_since(now).as_millis() as u64;
        (remaining > 0).then(|| Offer {
            entry: self.key().version,
            formats: vec![Format::PlainUtf8],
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

pub(crate) async fn read_hello(stream: &mut DataStream) -> Result<(), ClipboardError> {
    let hello: Hello = receive(stream).await?;
    if hello.version != PROTOCOL_VERSION {
        return Err(ClipboardError::Protocol);
    }
    Ok(())
}

pub(crate) async fn write_ready(
    stream: &mut DataStream,
    authority: Result<(), ClipboardError>,
) -> Result<(), ClipboardError> {
    let reply = match authority {
        Ok(()) => Reply::Ready {
            formats: vec![Format::PlainUtf8],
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
        },
    )
    .await?;
    match receive(stream).await? {
        Reply::Ready { formats } if formats == [Format::PlainUtf8] => Ok(()),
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
    text: &str,
    mut sent: impl FnMut(usize),
) -> Result<(), ClipboardError> {
    validate_text(text)?;
    send(
        stream,
        &Reply::Data {
            format: Format::PlainUtf8,
            length: text.len(),
        },
    )
    .await?;
    for chunk in text.as_bytes().chunks(CHUNK_BYTES) {
        stream
            .write_chunk(chunk)
            .await
            .map_err(|_| ClipboardError::Transport)?;
        sent(chunk.len());
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) async fn read_body(stream: &mut DataStream) -> Result<String, ClipboardError> {
    let length = match receive(stream).await? {
        Reply::Data {
            format: Format::PlainUtf8,
            length,
        } if length <= MAX_TEXT_BYTES => length,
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
    let text = String::from_utf8(bytes).map_err(|_| ClipboardError::Protocol)?;
    validate_text(&text)?;
    Ok(text)
}
#[cfg(all(test, not(target_arch = "wasm32")))]
mod current_tests {
    use super::*;

    async fn decode(records: &[&[u8]]) -> Result<String, ClipboardError> {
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
        read_body(&mut reader).await
    }

    #[tokio::test]
    async fn response_framing_distinguishes_empty_missing_and_malformed_values() {
        let empty = br#"{"type":"data","format":"plain_utf8","length":0}"#;
        let one = br#"{"type":"data","format":"plain_utf8","length":1}"#;
        let gone = br#"{"type":"unavailable","reason":"gone"}"#;
        assert_eq!(decode(&[empty]).await.unwrap(), "");
        assert_eq!(decode(&[gone]).await, Err(ClipboardError::Gone));
        assert!(decode(&[one]).await.is_err());
        assert_eq!(decode(&[one, b"ab"]).await, Err(ClipboardError::Protocol));
        assert_eq!(decode(&[one, b"\x00"]).await, Err(ClipboardError::Protocol));
        assert_eq!(decode(&[one, b"\xff"]).await, Err(ClipboardError::Protocol));
        assert_eq!(
            decode(&[empty, b"extra"]).await,
            Err(ClipboardError::Protocol)
        );
    }

    #[test]
    fn replacement_and_expiry_retire_the_original_entry_even_for_equal_formats() {
        let source = p2panda_core::SigningKey::generate().verifying_key();
        let now = std::time::Instant::now();
        let mut current = LocalCurrent::new(source, 17);
        let first = current.publish(HostRevision(4), true, now).unwrap();
        let second = current.publish(HostRevision(5), true, now).unwrap();
        assert_ne!(first, second);
        assert!(current.backing(first, now).is_none());
        assert_eq!(current.backing(second, now), Some(HostRevision(5)));
        assert!(current.offer(now + ENTRY_TTL).is_none());
    }
}

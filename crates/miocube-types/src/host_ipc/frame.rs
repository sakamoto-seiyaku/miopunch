//! MCIP wire framing. No transport, runtime or connection state.

use std::{io, time::Duration};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// 4-byte wire framing magic identifying MioCube local IPC frames.
pub const FRAME_MAGIC: [u8; 4] = *b"MCIP";

/// Current local IPC wire protocol version.
pub const IPC_VERSION: u16 = 2;

/// Maximum permitted payload length per frame (8 MiB).
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// Compact JSON budget per inventory page, excluding the control RPC envelope.
pub const INVENTORY_PAGE_BYTES: usize = 256 * 1024;

/// Maximum permitted payload length for the initial pre-authentication `Hello`
/// handshake frame (64 KiB), preventing unauthenticated peers from forcing
/// multi-megabyte buffer reservations before role/session checks.
pub const MAX_HELLO_FRAME_BYTES: usize = 64 * 1024;

/// Fixed frame header length: magic (4) + version (2) + kind (1) + reserved (1) + len (4).
pub const FRAME_HEADER_BYTES: usize = 12;

/// Maximum time allowed for a newly accepted IPC client to complete `Hello`.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum time allowed for writing a single IPC frame before treating the peer as stalled.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// A per-read payload limit, capped by the wire maximum even for trusted peers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameLimit(usize);

impl FrameLimit {
    pub const MAX: Self = Self(MAX_FRAME_BYTES);
    pub const HELLO: Self = Self(MAX_HELLO_FRAME_BYTES);

    pub fn new(bytes: usize) -> Self {
        Self(bytes.min(MAX_FRAME_BYTES))
    }

    fn check(self, size: usize) -> Result<(), FrameFault> {
        if size > self.0 {
            return Err(FrameFault::FrameTooLarge {
                size,
                limit: self.0,
            });
        }
        Ok(())
    }
}

impl From<usize> for FrameLimit {
    fn from(bytes: usize) -> Self {
        Self::new(bytes)
    }
}

/// Top-level frame payload encoding kind.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameKind {
    ControlJson = 1,
    BinaryPayload = 2,
}

impl TryFrom<u8> for FrameKind {
    type Error = FrameFault;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::ControlJson),
            2 => Ok(Self::BinaryPayload),
            other => Err(FrameFault::UnknownFrameKind(other)),
        }
    }
}

/// Typed high-throughput binary data channels carried over [`FrameKind::BinaryPayload`].
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BinaryChannelKind {
    VideoFrame = 1,
    AudioFrame = 2,
    CursorUpdate = 3,
    DesktopInputEvent = 4,
    FileChunk = 5,
    ClipboardChunk = 6,
    /// Raw bytes on a dedicated LocalAPI stream connection.
    LocalApiStream = 7,
}

impl TryFrom<u8> for BinaryChannelKind {
    type Error = FrameFault;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::VideoFrame),
            2 => Ok(Self::AudioFrame),
            3 => Ok(Self::CursorUpdate),
            4 => Ok(Self::DesktopInputEvent),
            5 => Ok(Self::FileChunk),
            6 => Ok(Self::ClipboardChunk),
            7 => Ok(Self::LocalApiStream),
            other => Err(FrameFault::UnknownBinaryChannel(other)),
        }
    }
}

/// Typed binary payload frame (1-byte channel discriminant + raw payload bytes).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BinaryFrame {
    pub channel: BinaryChannelKind,
    pub payload: Vec<u8>,
}

impl BinaryFrame {
    /// Compatibility path for callers requiring a standalone Vec. Prefer
    /// decode_owned on ingress to avoid compacting the body.
    pub fn decode(mut payload: Vec<u8>) -> Result<Self, FrameFault> {
        let channel = Self::decode_owned(payload.as_slice())?.channel;
        payload.remove(0);
        Ok(Self { channel, payload })
    }

    /// Keep the original owner (including a wiping guard) on every path.
    pub fn decode_owned<T: AsRef<[u8]>>(storage: T) -> Result<BinaryPayload<T>, FrameFault> {
        let bytes = storage.as_ref();
        FrameLimit::MAX.check(bytes.len())?;
        let tag = *bytes.first().ok_or(FrameFault::EmptyBinaryFrame)?;
        Ok(BinaryPayload {
            channel: BinaryChannelKind::try_from(tag)?,
            storage,
            offset: 1,
        })
    }
}

/// A checked window into a complete binary frame. Share the window, not
/// copies of its storage, when routing a chunk to multiple consumers.
pub struct BinaryPayload<T> {
    pub channel: BinaryChannelKind,
    storage: T,
    offset: usize,
}

impl<T: AsRef<[u8]>> BinaryPayload<T> {
    pub fn payload(&self) -> &[u8] {
        &self.storage.as_ref()[self.offset..]
    }

    /// Skip a protocol header relative to the current body, never the tag.
    pub fn advance(&mut self, bytes: usize) -> Result<(), FrameFault> {
        if bytes > self.payload().len() {
            return Err(FrameFault::ProtocolViolation(
                "truncated binary payload header".into(),
            ));
        }
        self.offset += bytes;
        Ok(())
    }

    pub fn into_parts(self) -> (T, usize) {
        (self.storage, self.offset)
    }
}

/// Errors on the local IPC connection, including rejection by the host.
#[derive(Debug, Error)]
pub enum FrameFault {
    #[error("IPC I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("invalid IPC frame magic: {0:?}")]
    InvalidMagic([u8; 4]),
    #[error("unsupported IPC protocol version: {0} (expected {IPC_VERSION})")]
    UnsupportedVersion(u16),
    #[error("unknown IPC frame kind: {0}")]
    UnknownFrameKind(u8),
    #[error("unknown IPC binary channel kind: {0}")]
    UnknownBinaryChannel(u8),
    #[error("IPC frame payload size {size} exceeds limit {limit}")]
    FrameTooLarge { size: usize, limit: usize },
    #[error("IPC binary frame payload is empty (missing channel tag)")]
    EmptyBinaryFrame,
    #[error("IPC JSON codec error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("IPC client rejected: {0}")]
    UnauthorizedClient(String),
    #[error("NO_INTERACTIVE_COMPANION")]
    NoInteractiveCompanion,
    #[error("IPC operation timed out: {0}")]
    Timeout(&'static str),
    #[error("IPC protocol violation: {0}")]
    ProtocolViolation(String),
}

pub fn decode_frame_header(
    header: &[u8; FRAME_HEADER_BYTES],
    limit: FrameLimit,
) -> Result<(FrameKind, usize), FrameFault> {
    let magic: [u8; 4] = [header[0], header[1], header[2], header[3]];
    if magic != FRAME_MAGIC {
        return Err(FrameFault::InvalidMagic(magic));
    }
    let version = u16::from_le_bytes([header[4], header[5]]);
    if version != IPC_VERSION {
        return Err(FrameFault::UnsupportedVersion(version));
    }
    let kind = FrameKind::try_from(header[6])?;
    let len = u32::from_le_bytes([header[8], header[9], header[10], header[11]]) as usize;
    limit.check(len)?;
    Ok((kind, len))
}

/// Encode the fixed MCIP header. Binary lengths include the channel tag.
pub fn encode_frame_header(
    kind: FrameKind,
    len: usize,
) -> Result<[u8; FRAME_HEADER_BYTES], FrameFault> {
    FrameLimit::MAX.check(len)?;
    let mut header = [0u8; FRAME_HEADER_BYTES];
    header[0..4].copy_from_slice(&FRAME_MAGIC);
    header[4..6].copy_from_slice(&IPC_VERSION.to_le_bytes());
    header[6] = kind as u8;
    header[7] = 0;
    header[8..12].copy_from_slice(&(len as u32).to_le_bytes());
    Ok(header)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn older_control_contract_is_rejected_at_the_header() {
        let mut header = encode_frame_header(FrameKind::ControlJson, 24).unwrap();
        assert_eq!(
            decode_frame_header(&header, FrameLimit::HELLO).unwrap(),
            (FrameKind::ControlJson, 24)
        );
        header[4..6].copy_from_slice(&1u16.to_le_bytes());
        assert!(matches!(
            decode_frame_header(&header, FrameLimit::HELLO),
            Err(FrameFault::UnsupportedVersion(1))
        ));
    }

    #[test]
    fn binary_window_keeps_original_allocation_and_checked_offsets() {
        let storage = vec![5, 1, 2, 3];
        let base = storage.as_ptr();
        let mut frame = BinaryFrame::decode_owned(storage).unwrap();
        assert_eq!(frame.channel, BinaryChannelKind::FileChunk);
        frame.advance(2).unwrap();
        assert!(frame.advance(usize::MAX).is_err());
        assert_eq!(frame.payload(), &[3]);
        let (storage, offset) = frame.into_parts();
        assert_eq!(storage.as_ptr(), base);
        assert_eq!(storage, [5, 1, 2, 3]);
        assert_eq!(offset, 3);
    }

    #[test]
    fn binary_window_validates_tag_and_total_frame_length() {
        assert!(BinaryFrame::decode_owned([7]).unwrap().payload().is_empty());
        assert!(matches!(
            BinaryFrame::decode_owned([]),
            Err(FrameFault::EmptyBinaryFrame)
        ));
        assert!(matches!(
            BinaryFrame::decode_owned([8]),
            Err(FrameFault::UnknownBinaryChannel(8))
        ));
        assert!(matches!(
            BinaryFrame::decode_owned(vec![7; MAX_FRAME_BYTES + 1]),
            Err(FrameFault::FrameTooLarge { .. })
        ));
    }

    #[test]
    fn binary_window_keeps_guard_until_last_consumer_or_decode_error() {
        use std::{cell::Cell, rc::Rc};

        struct Guard<'a>(&'a Cell<bool>, [u8; 2]);
        impl AsRef<[u8]> for Guard<'_> {
            fn as_ref(&self) -> &[u8] {
                &self.1
            }
        }
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                self.0.set(true);
            }
        }

        let dropped = Cell::new(false);
        let frame = Rc::new(BinaryFrame::decode_owned(Guard(&dropped, [7, 42])).unwrap());
        let routed = Rc::clone(&frame);
        drop(frame);
        assert_eq!(routed.payload(), &[42]);
        assert!(!dropped.get());
        drop(routed);
        assert!(dropped.replace(false));
        assert!(BinaryFrame::decode_owned(Guard(&dropped, [0, 42])).is_err());
        assert!(dropped.get());
    }
}

//! MCIP v1 wire format and connection-scoped LocalAPI stream leases.
//! The transport authenticates the peer; the codec never reads past a frame.

use std::{
    collections::HashSet,
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use serde::Serialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use zeroize::Zeroizing;

pub use miocube_types::host_ipc::frame::*;

const CLEAN_EOF: &str = "IPC stream closed cleanly";
const PARTIAL_EOF: &str = "IPC stream closed mid-frame";

/// Only EOF between frames can signal a clean write-half close.
pub fn is_clean_eof(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::UnexpectedEof && err.to_string() == CLEAN_EOF
}

/// Cancel-safe frame reader. Reads never go past the current frame, so secret
/// bytes cannot be left in a shared read-ahead allocation or copied on growth.
///
/// Safe to poll inside `tokio::select!` alongside timers or cancellation tokens:
/// dropping an in-flight read future preserves all already-buffered bytes so
/// subsequent calls continue decoding without stream desynchronization.
pub struct FrameReader {
    header: [u8; FRAME_HEADER_BYTES],
    header_read: usize,
    payload: Zeroizing<Vec<u8>>,
    payload_read: usize,
}

impl std::fmt::Debug for FrameReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrameReader")
            .field("header_read", &self.header_read)
            .field("payload_read", &self.payload_read)
            .finish_non_exhaustive()
    }
}

impl Default for FrameReader {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameReader {
    pub fn new() -> Self {
        Self {
            header: [0; FRAME_HEADER_BYTES],
            header_read: 0,
            payload: Zeroizing::default(),
            payload_read: 0,
        }
    }

    pub async fn read_zeroizing_frame_with_limit<R>(
        &mut self,
        reader: &mut R,
        max_frame_bytes: impl Into<FrameLimit>,
    ) -> Result<(FrameKind, Zeroizing<Vec<u8>>), FrameFault>
    where
        R: AsyncRead + Unpin,
    {
        while self.header_read < FRAME_HEADER_BYTES {
            let n = reader.read(&mut self.header[self.header_read..]).await?;
            if n == 0 {
                let detail = if self.header_read == 0 {
                    CLEAN_EOF
                } else {
                    PARTIAL_EOF
                };
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, detail).into());
            }
            self.header_read += n;
        }

        let (kind, len) = decode_frame_header(&self.header, max_frame_bytes.into())?;
        // Allocate before reading payload bytes, never while one is resident.
        if self.payload.len() != len {
            self.payload = Zeroizing::new(vec![0; len]);
        }
        while self.payload_read < len {
            let n = reader.read(&mut self.payload[self.payload_read..]).await?;
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, PARTIAL_EOF).into());
            }
            self.payload_read += n;
        }
        self.header_read = 0;
        self.payload_read = 0;
        Ok((kind, std::mem::take(&mut self.payload)))
    }

    /// Reads and validates a single raw frame using an explicit payload byte limit
    /// without losing buffered bytes if cancelled.
    pub async fn read_raw_frame_with_limit<R>(
        &mut self,
        reader: &mut R,
        max_frame_bytes: impl Into<FrameLimit>,
    ) -> Result<(FrameKind, Vec<u8>), FrameFault>
    where
        R: AsyncRead + Unpin,
    {
        let (kind, mut payload) = self
            .read_zeroizing_frame_with_limit(reader, max_frame_bytes)
            .await?;
        Ok((kind, std::mem::take(&mut *payload)))
    }

    /// Reads and validates a single raw frame without losing buffered bytes if cancelled.
    pub async fn read_raw_frame<R>(
        &mut self,
        reader: &mut R,
    ) -> Result<(FrameKind, Vec<u8>), FrameFault>
    where
        R: AsyncRead + Unpin,
    {
        self.read_raw_frame_with_limit(reader, FrameLimit::MAX)
            .await
    }
}

/// Reads and validates a single versioned length-prefixed raw frame.
///
/// For loops inside `tokio::select!`, prefer [`FrameReader`] so partial reads
/// are preserved across cancellations.
pub async fn read_raw_frame<R>(reader: &mut R) -> Result<(FrameKind, Vec<u8>), FrameFault>
where
    R: AsyncRead + Unpin,
{
    FrameReader::new().read_raw_frame(reader).await
}

/// Writes a single versioned length-prefixed raw frame and flushes `writer`.
pub async fn write_raw_frame<W>(
    writer: &mut W,
    kind: FrameKind,
    payload: &[u8],
) -> Result<(), FrameFault>
where
    W: AsyncWrite + Unpin,
{
    let header = encode_frame_header(kind, payload.len())?;
    write_record(writer, &header, payload).await
}

async fn write_record<W: AsyncWrite + Unpin>(
    writer: &mut W,
    header: &[u8],
    payload: &[u8],
) -> Result<(), FrameFault> {
    writer.write_all(header).await?;
    if !payload.is_empty() {
        writer.write_all(payload).await?;
    }
    writer.flush().await?;
    Ok(())
}

/// Write the channel with the header, without copying the payload.
pub async fn write_binary_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    channel: BinaryChannelKind,
    payload: &[u8],
) -> Result<(), FrameFault> {
    let len = payload.len().saturating_add(1);
    let mut prefix = [0; FRAME_HEADER_BYTES + 1];
    let header = encode_frame_header(FrameKind::BinaryPayload, len)?;
    prefix[..FRAME_HEADER_BYTES].copy_from_slice(&header);
    prefix[FRAME_HEADER_BYTES] = channel as u8;
    write_record(writer, &prefix, payload).await
}

/// A timed-out write may have sent a partial frame. Discard the connection.
pub async fn write_raw_frame_with_timeout<W: AsyncWrite + Unpin>(
    writer: &mut W,
    kind: FrameKind,
    payload: &[u8],
    timeout: Duration,
) -> Result<(), FrameFault> {
    tokio::time::timeout(timeout, write_raw_frame(writer, kind, payload))
        .await
        .map_err(|_| FrameFault::Timeout("IPC frame write"))?
}

/// Writes a serialized JSON payload as a `FrameKind::ControlJson` frame with a deadline.
pub async fn write_json_frame_with_timeout<W, T>(
    writer: &mut W,
    msg: &T,
    timeout: Duration,
) -> Result<(), FrameFault>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let payload = encode_json(msg)?;
    tokio::time::timeout(
        timeout,
        write_raw_frame(writer, FrameKind::ControlJson, &payload),
    )
    .await
    .map_err(|_| FrameFault::Timeout("json control frame write"))?
}

pub fn encode_json<T: Serialize>(message: &T) -> Result<Zeroizing<Vec<u8>>, FrameFault> {
    struct WipingWriter {
        bytes: Zeroizing<Vec<u8>>,
        oversized: Option<usize>,
    }

    impl io::Write for WipingWriter {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            let size = self.bytes.len().saturating_add(data.len());
            if size > MAX_FRAME_BYTES {
                self.oversized = Some(size);
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "IPC JSON payload exceeds the frame limit",
                ));
            }
            if size > self.bytes.capacity() {
                let capacity = size.max(self.bytes.capacity() * 2).min(MAX_FRAME_BYTES);
                let mut next = Zeroizing::new(Vec::with_capacity(capacity));
                next.extend_from_slice(&self.bytes);
                // Reallocation via Vec::reserve would free already-written
                // portions of a passphrase without wiping them.
                self.bytes = next;
            }
            self.bytes.extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut writer = WipingWriter {
        bytes: Zeroizing::new(Vec::with_capacity(128)),
        oversized: None,
    };
    let result = serde_json::to_writer(&mut writer, message);
    if let Some(size) = writer.oversized {
        return Err(FrameFault::FrameTooLarge {
            size,
            limit: MAX_FRAME_BYTES,
        });
    }
    result?;
    Ok(writer.bytes)
}

/// Writes a [`BinaryFrame`] with a deadline.
pub async fn write_binary_frame_with_timeout<W>(
    writer: &mut W,
    channel: BinaryChannelKind,
    payload: &[u8],
    timeout: Duration,
) -> Result<(), FrameFault>
where
    W: AsyncWrite + Unpin,
{
    tokio::time::timeout(timeout, write_binary_frame(writer, channel, payload))
        .await
        .map_err(|_| FrameFault::Timeout("binary frame write"))?
}

/// Each dedicated LocalAPI connection owns at most one stream. Hosts with
/// other kinds of leases can account for it against their shared quota.
pub(crate) trait StreamLeases: Send + Sync {
    fn next_connection_id(&self) -> u64;
    fn acquire_stream(&self, id: u64) -> Result<(), LeaseError>;
    fn release_connection(&self, id: u64);
    fn total_lease_count(&self) -> usize;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LeaseError(pub(crate) &'static str);

impl LeaseError {
    pub fn description(self) -> &'static str {
        self.0
    }
}

pub const MAX_TOTAL_LEASES: usize = 64;

struct LocalStreams {
    next_id: AtomicU64,
    active: Mutex<HashSet<u64>>,
}

impl StreamLeases for LocalStreams {
    fn next_connection_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    fn acquire_stream(&self, id: u64) -> Result<(), LeaseError> {
        let mut active = self.active.lock().expect("lease registry lock poisoned");
        if active.contains(&id) {
            return Err(LeaseError("lease is already held by this connection"));
        }
        if active.len() >= MAX_TOTAL_LEASES {
            return Err(LeaseError("global lease limit exceeded"));
        }
        active.insert(id);
        Ok(())
    }

    fn release_connection(&self, id: u64) {
        self.active
            .lock()
            .expect("lease registry lock poisoned")
            .remove(&id);
    }

    fn total_lease_count(&self) -> usize {
        self.active
            .lock()
            .expect("lease registry lock poisoned")
            .len()
    }
}

/// Clones share both the connection ID sequence and the live stream quota.
#[derive(Clone)]
pub struct LeaseRegistry(pub(crate) Arc<dyn StreamLeases>);

impl Default for LeaseRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl LeaseRegistry {
    pub fn new() -> Self {
        Self(Arc::new(LocalStreams {
            next_id: AtomicU64::new(1),
            active: Mutex::default(),
        }))
    }

    pub fn total_lease_count(&self) -> usize {
        self.0.total_lease_count()
    }
}

/// Dropping the connection, including while an open is pending, frees its lease.
pub struct ConnectionLeaseGuard {
    registry: LeaseRegistry,
    id: u64,
}

impl ConnectionLeaseGuard {
    pub fn allocate(registry: LeaseRegistry) -> Self {
        let id = registry.0.next_connection_id();
        Self { registry, id }
    }

    pub fn connection_id(&self) -> u64 {
        self.id
    }

    pub fn acquire_stream(&self) -> Result<(), LeaseError> {
        self.registry.0.acquire_stream(self.id)
    }
}

impl Drop for ConnectionLeaseGuard {
    fn drop(&mut self) {
        self.registry.0.release_connection(self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escaped_precode_pages_fit_individual_control_frames() {
        use miocube_types::{
            DigestId, NodeId,
            host_ipc::{
                NodeRunId, PrecodeQuery, PrecodeState, PrecodeSummary, UserControlResponse,
            },
        };

        let run_id = NodeRunId([7; 16]);
        let rows: Vec<_> = (0..16_384_u32)
            .map(|index| {
                let mut id = [0; 32];
                id[..4].copy_from_slice(&index.to_be_bytes());
                PrecodeSummary {
                    id: DigestId::from_bytes(id),
                    redeemer: NodeId::from_bytes([1; 32]),
                    note: Some("\\".repeat(256)),
                    expires_at_unix_ms: u64::MAX,
                    max_uses: Some(1),
                    saved_uses: Some(0),
                    count_trusted: true,
                    state: PrecodeState::Active,
                }
            })
            .collect();
        assert!(matches!(
            encode_json(&rows),
            Err(FrameFault::FrameTooLarge { .. })
        ));
        let mut next = Some(PrecodeQuery {
            run_id,
            cursor: None,
        });
        let mut seen = 0;
        while let Some(query) = next {
            let page = query
                .page(run_id, DigestId::from_bytes([9; 32]), &rows)
                .unwrap();
            next = page.next_query();
            let wire = encode_json(&UserControlResponse::Precodes { page }).unwrap();
            let UserControlResponse::Precodes { page } = serde_json::from_slice(&wire).unwrap()
            else {
                panic!("unexpected inventory reply")
            };
            assert!(!page.entries.is_empty());
            assert_eq!(page.entries, rows[seen..seen + page.entries.len()]);
            seen += page.entries.len();
        }
        assert_eq!(seen, rows.len());
    }

    #[tokio::test]
    async fn rejects_invalid_magic_unsupported_version_and_oversized_frames() {
        let (mut tx, mut rx) = tokio::io::duplex(1024);
        tx.write_all(b"BAD!\x01\x00\x01\x00\x00\x00\x00\x00")
            .await
            .unwrap();
        assert!(matches!(
            read_raw_frame(&mut rx).await,
            Err(FrameFault::InvalidMagic([b'B', b'A', b'D', b'!']))
        ));

        let (mut tx, mut rx) = tokio::io::duplex(1024);
        let mut hdr = [0u8; FRAME_HEADER_BYTES];
        hdr[0..4].copy_from_slice(&FRAME_MAGIC);
        hdr[4..6].copy_from_slice(&99u16.to_le_bytes());
        hdr[6] = FrameKind::ControlJson as u8;
        tx.write_all(&hdr).await.unwrap();
        assert!(matches!(
            read_raw_frame(&mut rx).await,
            Err(FrameFault::UnsupportedVersion(99))
        ));

        let (mut tx, mut rx) = tokio::io::duplex(1024);
        let mut hdr = [0u8; FRAME_HEADER_BYTES];
        hdr[0..4].copy_from_slice(&FRAME_MAGIC);
        hdr[4..6].copy_from_slice(&IPC_VERSION.to_le_bytes());
        hdr[6] = 250;
        tx.write_all(&hdr).await.unwrap();
        assert!(matches!(
            read_raw_frame(&mut rx).await,
            Err(FrameFault::UnknownFrameKind(250))
        ));

        let (mut tx, mut rx) = tokio::io::duplex(1024);
        let mut hdr = [0u8; FRAME_HEADER_BYTES];
        hdr[0..4].copy_from_slice(&FRAME_MAGIC);
        hdr[4..6].copy_from_slice(&IPC_VERSION.to_le_bytes());
        hdr[6] = FrameKind::BinaryPayload as u8;
        hdr[8..12].copy_from_slice(&((MAX_FRAME_BYTES as u32) + 1).to_le_bytes());
        tx.write_all(&hdr).await.unwrap();
        assert!(matches!(
            read_raw_frame(&mut rx).await,
            Err(FrameFault::FrameTooLarge {
                size,
                limit: MAX_FRAME_BYTES,
            }) if size == MAX_FRAME_BYTES + 1
        ));

        let (mut tx, _rx) = tokio::io::duplex(1024);
        let huge = vec![0u8; MAX_FRAME_BYTES + 1];
        assert!(matches!(
            write_raw_frame(&mut tx, FrameKind::BinaryPayload, &huge).await,
            Err(FrameFault::FrameTooLarge { .. })
        ));
    }

    #[tokio::test]
    async fn frame_reader_is_cancel_safe_across_split_writes_and_detects_partial_eof() {
        let (mut tx, mut rx) = tokio::io::duplex(128);
        let wire = b"MCIP\x01\x00\x01\x00\x05\x00\x00\x0012345";
        let mut reader = FrameReader::new();
        // Cancel after consuming each individual byte of both header and body.
        for byte in &wire[..wire.len() - 1] {
            tx.write_all(&[*byte]).await.unwrap();
            tokio::select! {
                biased;
                result = reader.read_raw_frame(&mut rx) => panic!("early frame: {result:?}"),
                _ = std::future::ready(()) => {}
            }
        }
        tx.write_all(b"5").await.unwrap();
        write_json_frame_with_timeout(&mut tx, &42, WRITE_TIMEOUT)
            .await
            .unwrap();
        tx.write_all(&FRAME_MAGIC).await.unwrap();
        drop(tx);
        for expected in [12345, 42] {
            let (kind, body) = reader.read_raw_frame(&mut rx).await.unwrap();
            assert_eq!(kind, FrameKind::ControlJson);
            assert_eq!(serde_json::from_slice::<u32>(&body).unwrap(), expected);
        }
        assert!(matches!(
            reader.read_raw_frame(&mut rx).await,
            Err(FrameFault::Io(err)) if err.kind() == io::ErrorKind::UnexpectedEof
                && err.to_string() == "IPC stream closed mid-frame"
        ));
    }

    #[tokio::test]
    async fn clean_eof_is_distinct_from_a_truncated_payload() {
        for (mut wire, detail) in [
            (&b""[..], "IPC stream closed cleanly"),
            (
                &b"MCIP\x01\x00\x01\x00\x02\x00\x00\x00x"[..],
                "IPC stream closed mid-frame",
            ),
        ] {
            assert!(matches!(
                read_raw_frame(&mut wire).await,
                Err(FrameFault::Io(err)) if err.kind() == io::ErrorKind::UnexpectedEof
                    && err.to_string() == detail && is_clean_eof(&err) == (detail == CLEAN_EOF)
            ));
        }
    }

    #[tokio::test]
    async fn header_limit_rejects_before_allocating_or_waiting_for_payload() {
        assert_eq!(FrameLimit::new(usize::MAX), FrameLimit::MAX);
        for (limit, bytes) in [(FrameLimit::HELLO, 65536), (FrameLimit::new(5), 5)] {
            let header = encode_frame_header(FrameKind::ControlJson, bytes + 1).unwrap();
            let mut reader = FrameReader::new();
            assert!(matches!(
                reader.read_raw_frame_with_limit(&mut &header[..], limit).await,
                Err(FrameFault::FrameTooLarge { size, limit }) if size == bytes + 1 && limit == bytes
            ));
            assert_eq!(reader.payload.capacity(), 0);
        }
    }

    #[tokio::test]
    async fn binary_tags_and_length_match_mcip_v1() {
        use BinaryChannelKind::*;
        for (tag, channel) in [
            (1, VideoFrame),
            (2, AudioFrame),
            (3, CursorUpdate),
            (4, DesktopInputEvent),
            (5, FileChunk),
            (6, ClipboardChunk),
            (7, LocalApiStream),
        ] {
            let mut wire = Vec::new();
            write_binary_frame_with_timeout(&mut wire, channel, &[0, 255], WRITE_TIMEOUT)
                .await
                .unwrap();
            assert_eq!(&wire[..12], b"MCIP\x01\x00\x02\x00\x03\x00\x00\x00");
            assert_eq!(&wire[12..], &[tag, 0, 255]);
            let (kind, payload) = read_raw_frame(&mut &wire[..]).await.unwrap();
            assert_eq!(kind, FrameKind::BinaryPayload);
            let decoded = BinaryFrame::decode(payload).unwrap();
            assert_eq!(decoded.channel, channel);
            assert_eq!(decoded.payload, [0, 255]);
            assert!(BinaryFrame::decode(vec![tag]).unwrap().payload.is_empty());
        }
        assert!(matches!(
            BinaryFrame::decode(vec![]),
            Err(FrameFault::EmptyBinaryFrame)
        ));
        assert!(matches!(
            BinaryFrame::decode(vec![8]),
            Err(FrameFault::UnknownBinaryChannel(8))
        ));
        let mut wire = Vec::new();
        assert!(matches!(
            write_binary_frame(&mut wire, LocalApiStream, &vec![0; MAX_FRAME_BYTES]).await,
            Err(FrameFault::FrameTooLarge { size, limit: MAX_FRAME_BYTES }) if size == MAX_FRAME_BYTES + 1
        ));
        assert!(wire.is_empty());
    }

    #[tokio::test]
    async fn stalled_writes_time_out_mid_frame() {
        let deadline = Duration::from_millis(10);
        let (mut tx, _rx) = tokio::io::duplex(1);
        assert!(matches!(
            write_raw_frame_with_timeout(&mut tx, FrameKind::ControlJson, b"{}", deadline).await,
            Err(FrameFault::Timeout("IPC frame write"))
        ));
        let (mut tx, _rx) = tokio::io::duplex(FRAME_HEADER_BYTES);
        assert!(matches!(
            write_json_frame_with_timeout(&mut tx, &1, deadline).await,
            Err(FrameFault::Timeout("json control frame write"))
        ));
        let (mut tx, _rx) = tokio::io::duplex(FRAME_HEADER_BYTES + 1);
        assert!(matches!(
            write_binary_frame_with_timeout(
                &mut tx,
                BinaryChannelKind::LocalApiStream,
                &[1],
                deadline
            )
            .await,
            Err(FrameFault::Timeout("binary frame write"))
        ));
    }

    #[tokio::test]
    async fn disconnect_releases_only_the_owning_connection_and_restores_capacity() {
        let leases = LeaseRegistry::new();
        let other: Vec<_> = (1..MAX_TOTAL_LEASES)
            .map(|_| ConnectionLeaseGuard::allocate(leases.clone()))
            .collect();
        for guard in &other {
            guard.acquire_stream().unwrap();
        }
        let (peer, mut stream) = tokio::io::duplex(1);
        let pending = ConnectionLeaseGuard::allocate(leases.clone());
        {
            let owner = ConnectionLeaseGuard::allocate(leases.clone());
            assert_ne!(owner.connection_id(), pending.connection_id());
            owner.acquire_stream().unwrap();
            assert!(owner.acquire_stream().is_err());
            assert!(pending.acquire_stream().is_err());
            assert_eq!(leases.total_lease_count(), MAX_TOTAL_LEASES);
            drop(peer);
            assert!(matches!(
                read_raw_frame(&mut stream).await,
                Err(FrameFault::Io(_))
            ));
        }
        assert_eq!(leases.total_lease_count(), MAX_TOTAL_LEASES - 1);
        pending.acquire_stream().unwrap();
        drop(other);
        assert_eq!(leases.total_lease_count(), 1);
        drop(pending);
        assert_eq!(leases.total_lease_count(), 0);
    }
}

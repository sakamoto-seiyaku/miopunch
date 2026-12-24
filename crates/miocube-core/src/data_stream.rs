//! Bounded application records on an admitted SDK stream, on Native and WASM.
//!
//! Each operation carries at most one 64 KiB record. QUIC supplies backpressure;
//! callers do not enqueue an entire file or retain an unbounded output queue.
use std::{io, time::Duration};

use iroh::endpoint::{Connection, RecvStream, SendStream};
use serde::{Serialize, de::DeserializeOwned};

pub const CHUNK_BYTES: usize = 64 * 1024;
const IDLE: Duration = Duration::from_secs(60);
const CONTROL_BYTES: usize = 4096;
/// Hard ceiling of an explicitly bounded control record (`*_control_limited`).
/// Default records stay at [`CHUNK_BYTES`]; only validated, bounded messages
/// (a High-DPI cursor shape) may opt in to more.
pub(crate) const CONTROL_LIMITED_MAX_BYTES: usize = 384 * 1024;
#[cfg(not(target_arch = "wasm32"))]
const RAW_SCRATCH_MAX_CAPACITY: usize = 2 * 1024 * 1024;

pub struct DataStream {
    send: DataWriter,
    recv: DataReader,
}

pub struct DataWriter {
    inner: Option<Writer>,
    finished: Option<FinishedWriter>,
    terminated: bool,
    #[cfg(not(target_arch = "wasm32"))]
    raw_scratch: Vec<u8>,
}
pub struct DataReader(Reader, ReadRecord);
#[derive(Default)]
struct ReadRecord {
    length: [u8; 4],
    length_read: usize,
    bytes: Option<Vec<u8>>,
    bytes_read: usize,
}
enum Writer {
    Quic(SendStream),
    Local(Option<tokio::io::DuplexStream>),
}
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
enum FinishedWriter {
    Quic(SendStream),
    Local,
}
enum Reader {
    Quic(RecvStream),
    Local(Option<tokio::io::DuplexStream>),
}

impl Writer {
    fn cancel(&mut self) {
        match self {
            Self::Quic(stream) => {
                let _ = stream.reset(1u32.into());
            }
            Self::Local(stream) => {
                drop(stream.take());
            }
        }
    }
}

struct InFlightWriter(Option<Writer>);

impl Drop for InFlightWriter {
    fn drop(&mut self) {
        if let Some(mut writer) = self.0.take() {
            writer.cancel();
        }
    }
}

fn transport(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}

impl DataStream {
    pub fn from_parts(send: SendStream, recv: RecvStream) -> Self {
        Self {
            send: DataWriter::new(Writer::Quic(send)),
            recv: DataReader(Reader::Quic(recv), ReadRecord::default()),
        }
    }

    pub(crate) fn into_quic_parts(self) -> (SendStream, RecvStream) {
        match (self.send.inner, self.recv.0) {
            (Some(Writer::Quic(send)), Reader::Quic(recv)) => (send, recv),
            _ => unreachable!("a carrier control stream is QUIC-backed"),
        }
    }

    pub(crate) fn quic_control(&self) -> iroh::endpoint::StreamControl {
        match &self.send.inner {
            Some(Writer::Quic(send)) => send.control(),
            _ => unreachable!("a carrier control stream is QUIC-backed"),
        }
    }

    /// The application-facing record stream on a retained byte channel.
    pub fn local(capacity: usize) -> (Self, tokio::io::DuplexStream, tokio::io::DuplexStream) {
        let (send, read) = tokio::io::duplex(capacity);
        let (write, recv) = tokio::io::duplex(capacity);
        (
            Self {
                send: DataWriter::new(Writer::Local(Some(send))),
                recv: DataReader(Reader::Local(Some(recv)), ReadRecord::default()),
            },
            read,
            write,
        )
    }
    pub(crate) fn stream_id(&self) -> Option<u64> {
        match (&self.send.inner, &self.send.finished) {
            (Some(Writer::Quic(stream)), _) | (_, Some(FinishedWriter::Quic(stream))) => {
                Some(stream.id().into())
            }
            _ => None,
        }
    }

    pub async fn open(connection: &Connection) -> io::Result<Self> {
        let (send, recv) = n0_future::time::timeout(IDLE, connection.open_bi())
            .await
            .map_err(transport)?
            .map_err(transport)?;
        Ok(Self::from_parts(send, recv))
    }

    pub async fn accept(connection: &Connection) -> io::Result<Self> {
        let (send, recv) = n0_future::time::timeout(IDLE, connection.accept_bi())
            .await
            .map_err(transport)?
            .map_err(transport)?;
        Ok(Self::from_parts(send, recv))
    }

    pub async fn write_chunk(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.send.write_chunk(bytes).await
    }

    pub async fn read_chunk(&mut self) -> io::Result<Vec<u8>> {
        self.recv.read_chunk().await
    }

    pub async fn read_chunk_or_end(&mut self) -> io::Result<Option<Vec<u8>>> {
        self.recv.read_chunk_or_end().await
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub async fn read_chunk_without_timeout(&mut self) -> io::Result<Option<Vec<u8>>> {
        self.recv.read_chunk_without_timeout().await
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub async fn wait_until_sent(&self) -> io::Result<()> {
        match (&self.send.inner, &self.send.finished) {
            (Some(Writer::Quic(stream)), _) | (_, Some(FinishedWriter::Quic(stream))) => {
                match n0_future::time::timeout(IDLE, stream.stopped())
                    .await
                    .map_err(transport)?
                    .map_err(transport)?
                {
                    Some(_) => Err(io::Error::from(io::ErrorKind::ConnectionAborted)),
                    None => Ok(()),
                }
            }
            (Some(Writer::Local(_)), _) | (_, Some(FinishedWriter::Local)) => Ok(()),
            (None, None) => Err(io::Error::from(io::ErrorKind::BrokenPipe)),
        }
    }

    /// Independent read/write ownership permits duplex consumers to await a
    /// read while writing, without introducing a runtime queue between them.
    pub fn split(self) -> (DataWriter, DataReader) {
        (self.send, self.recv)
    }

    pub fn finish(&mut self) -> io::Result<()> {
        self.send.finish()
    }

    pub fn cancel(&mut self) {
        self.send.cancel();
        self.recv.cancel();
    }

    pub async fn write_control(&mut self, value: &impl Serialize) -> io::Result<()> {
        self.send.write_control(value).await
    }

    pub async fn read_control<T: DeserializeOwned>(&mut self) -> io::Result<T> {
        self.recv.read_control().await
    }

    pub async fn write_control_limited(
        &mut self,
        value: &impl Serialize,
        limit: usize,
    ) -> io::Result<()> {
        self.send.write_control_limited(value, limit).await
    }

    pub async fn read_control_limited<T: DeserializeOwned>(
        &mut self,
        limit: usize,
    ) -> io::Result<T> {
        self.recv.read_control_limited(limit).await
    }
}

/// Read-only stream observation, including while the writer is borrowed by a
/// blocked bootstrap write. Drop with the media epoch.
pub struct DeliveryMonitor(iroh::endpoint::StreamControl);

impl DeliveryMonitor {
    pub fn progress(&self) -> Option<(u64, u64, u64)> {
        self.0.delivery_progress()
    }
}

/// One bounded delta chain per stream. Bootstrap progress has its own
/// deadline and is not aged as a delta. A full ledger requires a reset,
/// not eviction of the oldest (and potentially stale) picture.
#[derive(Default)]
pub struct DeltaFlight {
    frames: std::collections::VecDeque<(u64, n0_future::time::Instant)>,
    end: u64,
}

impl DeltaFlight {
    pub fn record(&mut self, end: u64, started: n0_future::time::Instant) -> bool {
        if end <= self.end || self.frames.len() >= 256 {
            return false;
        }
        self.end = end;
        self.frames.push_back((end, started));
        true
    }

    /// Retire only whole frames covered by the supplied contiguous frontier.
    /// Returns the admission time of the oldest outstanding picture.
    pub fn advance(&mut self, frontier: u64) -> Option<n0_future::time::Instant> {
        while self.frames.front().is_some_and(|(end, _)| *end <= frontier) {
            self.frames.pop_front();
        }
        self.frames.front().map(|(_, started)| *started)
    }
}

impl DataWriter {
    fn new(inner: Writer) -> Self {
        Self {
            inner: Some(inner),
            finished: None,
            terminated: false,
            #[cfg(not(target_arch = "wasm32"))]
            raw_scratch: Vec::new(),
        }
    }

    pub fn delivery_monitor(&self) -> Option<DeliveryMonitor> {
        match &self.inner {
            Some(Writer::Quic(stream)) => Some(DeliveryMonitor(stream.control())),
            _ => None,
        }
    }

    /// Accepted end, contiguous QUIC ACK end and peer MAX_STREAM_DATA.
    /// This is transport progress, not evidence of presentation.
    pub fn delivery_progress(&self) -> Option<(u64, u64, u64)> {
        match &self.inner {
            Some(Writer::Quic(stream)) => stream.delivery_progress(),
            _ => None,
        }
    }

    pub async fn write_control(&mut self, value: &impl Serialize) -> io::Result<()> {
        self.write_control_limited(value, CONTROL_BYTES).await
    }

    /// Like [`Self::write_control`] with a caller chosen record budget, capped
    /// at [`CONTROL_LIMITED_MAX_BYTES`]. Only for messages whose bounded size is
    /// validated.
    pub async fn write_control_limited(
        &mut self,
        value: &impl Serialize,
        limit: usize,
    ) -> io::Result<()> {
        if self.terminated {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        let limit = limit.min(CONTROL_LIMITED_MAX_BYTES);
        let bytes = serde_json::to_vec(value)?;
        if bytes.len() > limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "control record too large",
            ));
        }
        if matches!(self.inner, Some(Writer::Local(_))) {
            return self.write_record_without_timeout(&bytes, limit).await;
        }
        n0_future::time::timeout(IDLE, self.write_record_without_timeout(&bytes, limit))
            .await
            .map_err(transport)?
    }

    pub async fn write_chunk(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.terminated {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if matches!(self.inner, Some(Writer::Local(_))) {
            return self.write_chunk_without_timeout(bytes).await;
        }
        n0_future::time::timeout(IDLE, self.write_chunk_without_timeout(bytes))
            .await
            .map_err(transport)?
    }
    pub(crate) async fn write_chunk_without_timeout(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.write_record_without_timeout(bytes, CHUNK_BYTES).await
    }

    async fn write_record_without_timeout(
        &mut self,
        bytes: &[u8],
        max_record: usize,
    ) -> io::Result<()> {
        self.write_parts(&[], bytes, max_record).await
    }

    pub(crate) async fn write_tagged(&mut self, tag: u8, data: &[u8]) -> io::Result<()> {
        let local = matches!(self.inner, Some(Writer::Local(_)));
        let prefix = [tag];
        let write = self.write_parts(&prefix, data, CHUNK_BYTES);
        if local {
            return write.await;
        }
        n0_future::time::timeout(IDLE, write)
            .await
            .map_err(transport)?
    }

    async fn write_parts(
        &mut self,
        prefix: &[u8],
        bytes: &[u8],
        max_record: usize,
    ) -> io::Result<()> {
        if self.terminated {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        let len = prefix.len().saturating_add(bytes.len());
        if len > max_record {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "record too large",
            ));
        }
        let mut frame = Vec::with_capacity(4 + len);
        frame.extend_from_slice(&(len as u32).to_be_bytes());
        frame.extend_from_slice(prefix);
        frame.extend_from_slice(bytes);
        self.terminated = true;
        let mut guard = InFlightWriter(self.inner.take());
        let result = match &mut guard.0 {
            Some(Writer::Quic(stream)) => stream.write_all(&frame).await.map_err(Into::into),
            Some(Writer::Local(Some(stream))) => {
                use tokio::io::AsyncWriteExt;
                stream.write_all(&frame).await
            }
            Some(Writer::Local(None)) | None => Err(io::ErrorKind::BrokenPipe.into()),
        };
        if result.is_ok() {
            self.inner = guard.0.take();
            self.terminated = false;
        }
        result
    }

    pub fn finish(&mut self) -> io::Result<()> {
        if self.terminated {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        let result = match self.inner.take() {
            Some(Writer::Quic(mut stream)) => {
                let res = stream.finish().map_err(transport);
                if res.is_ok() {
                    self.finished = Some(FinishedWriter::Quic(stream));
                }
                res
            }
            Some(Writer::Local(mut stream)) => {
                drop(stream.take());
                self.finished = Some(FinishedWriter::Local);
                Ok(())
            }
            None => Err(io::ErrorKind::BrokenPipe.into()),
        };
        self.terminated = true;
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.raw_scratch = Vec::new();
        }
        result
    }
    pub fn cancel(&mut self) {
        self.terminated = true;
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.raw_scratch = Vec::new();
        }
        if let Some(mut writer) = self.inner.take() {
            writer.cancel();
        }
        if let Some(FinishedWriter::Quic(mut stream)) = self.finished.take() {
            let _ = stream.reset(1u32.into());
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn reset(&mut self, code: u32) {
        self.terminated = true;
        self.raw_scratch = Vec::new();
        if let Some(writer) = self.inner.take() {
            match writer {
                Writer::Quic(mut stream) => {
                    let _ = stream.reset(code.into());
                }
                Writer::Local(mut stream) => {
                    drop(stream.take());
                }
            }
        }
        if let Some(FinishedWriter::Quic(mut stream)) = self.finished.take() {
            let _ = stream.reset(code.into());
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub async fn write_raw(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.terminated {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        match &mut self.inner {
            Some(Writer::Quic(stream)) => stream.write_all(bytes).await.map_err(Into::into),
            Some(Writer::Local(Some(stream))) => {
                use tokio::io::AsyncWriteExt;
                stream.write_all(bytes).await
            }
            Some(Writer::Local(None)) | None => Err(io::ErrorKind::BrokenPipe.into()),
        }
    }

    /// Coalesce a header and payload into a single underlying write, reusing a
    /// bounded scratch buffer to avoid splitting frames across two QUIC writes.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn write_raw_pair(&mut self, head: &[u8], body: &[u8]) -> io::Result<()> {
        if self.terminated {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if self.raw_scratch.capacity() > RAW_SCRATCH_MAX_CAPACITY {
            self.raw_scratch = Vec::new();
        }
        if body.is_empty() {
            return self.write_raw(head).await;
        }
        if head.is_empty() {
            return self.write_raw(body).await;
        }
        let total = head.len().checked_add(body.len()).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "raw write pair too large")
        })?;
        self.raw_scratch.clear();
        if self.raw_scratch.capacity() < total {
            if total > RAW_SCRATCH_MAX_CAPACITY {
                self.raw_scratch.reserve_exact(total);
            } else if self.raw_scratch.capacity().saturating_mul(2) > RAW_SCRATCH_MAX_CAPACITY {
                self.raw_scratch.reserve_exact(RAW_SCRATCH_MAX_CAPACITY);
            } else {
                self.raw_scratch.reserve(total);
            }
        }
        self.raw_scratch.extend_from_slice(head);
        self.raw_scratch.extend_from_slice(body);
        let result = match &mut self.inner {
            Some(Writer::Quic(stream)) => stream
                .write_all(&self.raw_scratch)
                .await
                .map_err(Into::into),
            Some(Writer::Local(Some(stream))) => {
                use tokio::io::AsyncWriteExt;
                stream.write_all(&self.raw_scratch).await
            }
            Some(Writer::Local(None)) | None => Err(io::ErrorKind::BrokenPipe.into()),
        };
        if self.raw_scratch.capacity() > RAW_SCRATCH_MAX_CAPACITY {
            self.raw_scratch = Vec::new();
        }
        result
    }

    #[cfg(all(any(test, feature = "miocube-test-hooks"), not(target_arch = "wasm32")))]
    pub fn raw_scratch_capacity(&self) -> usize {
        self.raw_scratch.capacity()
    }
}

impl Reader {
    async fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        match self {
            Reader::Quic(stream) => stream
                .read(bytes)
                .await
                .map(|n| n.unwrap_or(0))
                .map_err(Into::into),
            Reader::Local(Some(stream)) => {
                use tokio::io::AsyncReadExt;
                stream.read(bytes).await
            }
            Reader::Local(None) => Ok(0),
        }
    }
}

pub(crate) fn decode_control<T: DeserializeOwned>(bytes: &[u8]) -> io::Result<T> {
    decode_control_limited(bytes, CONTROL_BYTES)
}

pub(crate) fn decode_control_limited<T: DeserializeOwned>(
    bytes: &[u8],
    limit: usize,
) -> io::Result<T> {
    if bytes.len() > limit.min(CONTROL_LIMITED_MAX_BYTES) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "control record too large",
        ));
    }
    Ok(serde_json::from_slice(bytes)?)
}

impl DataReader {
    pub async fn read_control<T: DeserializeOwned>(&mut self) -> io::Result<T> {
        let bytes = self
            .read_record_or_end(CONTROL_BYTES)
            .await?
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::UnexpectedEof, "application stream ended")
            })?;
        decode_control(&bytes)
    }

    pub async fn read_control_limited<T: DeserializeOwned>(
        &mut self,
        limit: usize,
    ) -> io::Result<T> {
        let limit = limit.min(CONTROL_LIMITED_MAX_BYTES);
        let bytes = self.read_record_or_end(limit).await?.ok_or_else(|| {
            io::Error::new(io::ErrorKind::UnexpectedEof, "application stream ended")
        })?;
        decode_control_limited(&bytes, limit)
    }

    pub async fn read_control_or_end<T: DeserializeOwned>(&mut self) -> io::Result<Option<T>> {
        let Some(bytes) = self.read_record_or_end(CONTROL_BYTES).await? else {
            return Ok(None);
        };
        decode_control(&bytes).map(Some)
    }

    pub async fn read_chunk(&mut self) -> io::Result<Vec<u8>> {
        self.read_chunk_or_end()
            .await?
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "application stream ended"))
    }

    /// Clean FIN is distinct from a truncated record or a reset. Duplex TCP
    /// consumers can half-close without suppressing actual transport failures.
    pub async fn read_chunk_or_end(&mut self) -> io::Result<Option<Vec<u8>>> {
        self.read_record_or_end(CHUNK_BYTES).await
    }

    async fn read_record_or_end(&mut self, max_record: usize) -> io::Result<Option<Vec<u8>>> {
        if matches!(self.0, Reader::Local(_)) {
            return self.read_record_without_timeout(max_record).await;
        }
        n0_future::time::timeout(IDLE, self.read_record_without_timeout(max_record))
            .await
            .map_err(transport)?
    }

    pub async fn read_chunk_without_timeout(&mut self) -> io::Result<Option<Vec<u8>>> {
        self.read_record_without_timeout(CHUNK_BYTES).await
    }

    async fn read_record_without_timeout(
        &mut self,
        max_record: usize,
    ) -> io::Result<Option<Vec<u8>>> {
        // Keep framing progress in the reader, rather than the read future.
        // Terminal completion can stop consuming input and then use this same
        // reader to drain the final input record before its empty receipt.
        let Self(reader, record) = self;
        while record.length_read < record.length.len() {
            let count = reader
                .read(&mut record.length[record.length_read..])
                .await?;
            if count == 0 {
                return if record.length_read == 0 {
                    Ok(None)
                } else {
                    Err(io::ErrorKind::UnexpectedEof.into())
                };
            }
            record.length_read += count;
        }
        if record.bytes.is_none() {
            let length = u32::from_be_bytes(record.length) as usize;
            if length > max_record {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "record too large",
                ));
            }
            record.bytes = Some(vec![0; length]);
        }
        let bytes = record.bytes.as_mut().expect("record length was read");
        while record.bytes_read < bytes.len() {
            let count = reader.read(&mut bytes[record.bytes_read..]).await?;
            if count == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            record.bytes_read += count;
        }
        let bytes = record.bytes.take().expect("record body was read");
        record.length_read = 0;
        record.bytes_read = 0;
        Ok(Some(bytes))
    }

    pub fn cancel(&mut self) {
        match &mut self.0 {
            Reader::Quic(stream) => {
                let _ = stream.stop(1u32.into());
            }
            Reader::Local(stream) => {
                drop(stream.take());
            }
        }
        self.1 = ReadRecord::default();
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn stop(&mut self, code: u32) {
        match &mut self.0 {
            Reader::Quic(stream) => {
                let _ = stream.stop(code.into());
            }
            Reader::Local(stream) => {
                drop(stream.take());
            }
        }
        self.1 = ReadRecord::default();
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub async fn read_raw(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf).await
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub async fn read_raw_exact(&mut self, buf: &mut [u8]) -> io::Result<()> {
        let mut read = 0;
        while read < buf.len() {
            let count = self.0.read(&mut buf[read..]).await?;
            if count == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            read += count;
        }
        Ok(())
    }

    /// Reads an exact `buf.len()` prefix; returns `Ok(false)` on clean EOF at
    /// byte 0, `Ok(true)` when filled, or `UnexpectedEof` on a truncated read.
    #[cfg(all(any(test, feature = "miocube-test-hooks"), not(target_arch = "wasm32")))]
    pub async fn read_raw_or_eof(&mut self, buf: &mut [u8]) -> io::Result<bool> {
        let mut read = 0;
        while read < buf.len() {
            let count = self.0.read(&mut buf[read..]).await?;
            if count == 0 {
                return if read == 0 {
                    Ok(false)
                } else {
                    Err(io::ErrorKind::UnexpectedEof.into())
                };
            }
            read += count;
        }
        Ok(true)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Both endpoints see real record framing, including partial reads and
    /// EOF. The tiny duplex buffers force multiple polls per record.
    fn local_pair(capacity: usize) -> (DataStream, DataStream) {
        let (client, read, write) = DataStream::local(capacity);
        let peer = DataStream {
            send: DataWriter::new(Writer::Local(Some(write))),
            recv: DataReader(Reader::Local(Some(read)), ReadRecord::default()),
        };
        (client, peer)
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn a_target_write_failure_after_ready_never_completes_an_exchange() {
        use crate::forwarding::{Exchange, Open, Ready, exchange, serve_tcp_exchange};
        for response_bytes in [0, 1] {
            let (client, mut server) = local_pair(2);
            let (socket, mut target) = tokio::io::duplex(1);
            target.write_all(b"!").await.unwrap();
            let serve = async {
                let open = server.read_control::<Open>().await.unwrap();
                assert_eq!(open.tcp_response_bytes, Some(response_bytes));
                server
                    .write_control(&Ready { connected: true })
                    .await
                    .unwrap();
                drop(target);
                serve_tcp_exchange(server, socket, response_bytes).await
            };
            let request = exchange(
                client,
                "127.0.0.1:99".parse().unwrap(),
                b"request",
                Exchange::Tcp { response_bytes },
            );
            let (result, served) = tokio::join!(request, serve);
            assert!(served.is_err());
            assert!(result.is_err());
        }
    }

    #[tokio::test]
    async fn partial_detached_record_cannot_acknowledge_a_full_terminal_queue() {
        use crate::terminal::{self, TerminalOutput};
        let (client, mut peer) = local_pair(2);
        let (_input, outgoing) = tokio::sync::mpsc::channel(1);
        let (incoming, mut records) = terminal::output_queue();
        let cancel = tokio_util::sync::CancellationToken::new();
        let consume = terminal::consume_on_stream(
            client,
            std::future::pending(),
            &cancel,
            outgoing,
            incoming,
            true,
        );
        let send = async {
            for n in 0..terminal::QUEUE_CAPACITY {
                peer.write_chunk(&[1, n as u8]).await.unwrap();
            }
            // Truncate the last record after its length prefix.
            let Some(Writer::Local(Some(wire))) = &mut peer.send.inner else {
                unreachable!()
            };
            wire.write_u32(1).await.unwrap();
            peer.finish().unwrap();
            assert!(peer.read_chunk_or_end().await.unwrap().is_none());
        };
        let (completed, ()) = tokio::join!(consume, send);
        assert!(!completed);
        for n in 0..terminal::QUEUE_CAPACITY {
            assert!(
                matches!(records.recv().await, Some(TerminalOutput::Bytes { data }) if data == [n as u8])
            );
        }
        assert!(records.recv().await.is_none());
    }

    #[test]
    fn short_writes_and_partial_drain_do_not_reset_oldest_delta() {
        let mut flight = DeltaFlight::default();
        let first = n0_future::time::Instant::now();
        for i in 1..=256 {
            assert!(flight.record(i * 1000, first + Duration::from_millis(i)));
        }
        assert!(!flight.record(257000, first));
        assert_eq!(flight.advance(999), Some(first + Duration::from_millis(1)));
        assert_eq!(flight.advance(1500), Some(first + Duration::from_millis(2)));
        assert_eq!(flight.advance(256000), None);
        assert!(!flight.record(256000, first));
    }

    #[test]
    fn local_writer_never_fabricates_transport_credit() {
        let (stream, _, _) = DataStream::local(16);
        assert_eq!(stream.split().0.delivery_progress(), None);
    }
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn cancelled_partial_record_closes_the_writer() {
        for control in [false, true] {
            let (stream, mut outbound, _peer) = DataStream::local(5);
            let (mut writer, _) = stream.split();
            {
                let writing = async {
                    if control {
                        writer.write_control(&"payload").await
                    } else {
                        writer.write_chunk(b"payload").await
                    }
                };
                tokio::pin!(writing);
                assert!(futures_util::poll!(&mut writing).is_pending());
            }
            let mut partial = Vec::new();
            outbound.read_to_end(&mut partial).await.unwrap();
            assert_eq!(partial.len(), 5);
            assert_eq!(
                writer.write_chunk(b"next").await.unwrap_err().kind(),
                io::ErrorKind::BrokenPipe
            );
            assert_eq!(
                writer.write_control(&"next").await.unwrap_err().kind(),
                io::ErrorKind::BrokenPipe
            );
        }
    }

    #[tokio::test]
    async fn cancelling_local_reader_releases_peer_and_partial_record() {
        let (stream, _outbound, mut peer) = DataStream::local(4);
        let (_, mut reader) = stream.split();
        peer.write_all(&8u32.to_be_bytes()).await.unwrap();
        {
            let reading = reader.read_chunk();
            tokio::pin!(reading);
            assert!(futures_util::poll!(&mut reading).is_pending());
        }
        assert_eq!(reader.1.bytes.as_ref().map(Vec::len), Some(8));
        let writing = peer.write_all(b"12345678");
        tokio::pin!(writing);
        assert!(futures_util::poll!(&mut writing).is_pending());
        reader.cancel();
        assert!(reader.1.bytes.is_none());
        assert_eq!(reader.1.length_read, 0);
        assert_eq!(writing.await.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
        assert!(reader.read_chunk_or_end().await.unwrap().is_none());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn stopping_local_reader_releases_peer_without_dropping_reader() {
        let (stream, _outbound, mut peer) = DataStream::local(4);
        let (_, mut reader) = stream.split();
        let writing = peer.write_all(b"12345678");
        tokio::pin!(writing);
        assert!(futures_util::poll!(&mut writing).is_pending());
        reader.stop(3);
        assert_eq!(writing.await.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
        assert!(reader.read_chunk_or_end().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn limited_control_carries_records_above_chunk_but_defaults_stay_bounded() {
        let big = vec!["x".repeat(CHUNK_BYTES + 1024)];
        let (mut stream, mut outbound, _peer) = DataStream::local(CONTROL_LIMITED_MAX_BYTES * 2);
        assert!(stream.write_control(&big).await.is_err());
        assert!(
            stream
                .write_control_limited(&big, CONTROL_LIMITED_MAX_BYTES + 1)
                .await
                .is_ok()
        );
        let too_big = vec!["x".repeat(CONTROL_LIMITED_MAX_BYTES)];
        assert!(
            stream
                .write_control_limited(&too_big, usize::MAX)
                .await
                .is_err()
        );
        let mut len = [0u8; 4];
        outbound.read_exact(&mut len).await.unwrap();
        let mut body = vec![0; u32::from_be_bytes(len) as usize];
        outbound.read_exact(&mut body).await.unwrap();
        // The default reader rejects an oversized record; the limited one accepts it.
        let (stream2, _o, mut feed) = DataStream::local(CONTROL_LIMITED_MAX_BYTES * 2);
        let (_, mut reader) = stream2.split();
        let frame = [&(body.len() as u32).to_be_bytes()[..], &body].concat();
        feed.write_all(&frame).await.unwrap();
        let back: Vec<String> = reader
            .read_control_limited(CONTROL_LIMITED_MAX_BYTES)
            .await
            .unwrap();
        assert_eq!(back, big);
        feed.write_all(&frame).await.unwrap();
        assert!(reader.read_control::<Vec<String>>().await.is_err());
    }

    #[tokio::test]
    async fn cancelled_record_read_keeps_prefix_and_payload_progress() {
        let payload = b"record";
        let frame = [&(payload.len() as u32).to_be_bytes()[..], payload].concat();
        for split in [1, 3, 4, 5, 8] {
            let (stream, _outbound, mut peer) = DataStream::local(64);
            let (_, mut reader) = stream.split();
            peer.write_all(&frame[..split]).await.unwrap();
            {
                let reading = reader.read_chunk();
                tokio::pin!(reading);
                assert!(futures_util::poll!(&mut reading).is_pending());
            }
            peer.write_all(&frame[split..]).await.unwrap();
            assert_eq!(reader.read_chunk().await.unwrap(), payload);
            peer.shutdown().await.unwrap();
            assert!(reader.read_chunk_or_end().await.unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn oversized_control_header_is_rejected_before_reading_payload() {
        let header = ((CONTROL_BYTES + 1) as u32).to_be_bytes();

        let (stream, _outbound, mut peer) = DataStream::local(64);
        let (_, mut reader) = stream.split();
        peer.write_all(&header).await.unwrap();
        let err = tokio::time::timeout(Duration::from_millis(200), reader.read_control::<String>())
            .await
            .expect("read_control must reject oversized length header without waiting for payload")
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let (stream, _outbound, mut peer) = DataStream::local(64);
        let (_, mut reader) = stream.split();
        peer.write_all(&header).await.unwrap();
        let err = tokio::time::timeout(
            Duration::from_millis(200),
            reader.read_control_or_end::<String>(),
        )
        .await
        .expect(
            "read_control_or_end must reject oversized length header without waiting for payload",
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn wait_until_sent_rejects_cancelled_stream_and_allows_finished_local() {
        let (mut local_ok, _outbound, _peer) = DataStream::local(64);
        local_ok.write_control(&"ok").await.unwrap();
        local_ok.finish().unwrap();
        assert_eq!(
            local_ok.finish().unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
        local_ok.wait_until_sent().await.unwrap();

        let (mut cancelled, _outbound, _peer) = DataStream::local(64);
        cancelled.cancel();
        assert_eq!(
            cancelled.wait_until_sent().await.unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) async fn quic_pair() -> (iroh::Endpoint, iroh::Endpoint, Connection, Connection) {
        const TEST_ALPN: &[u8] = b"miocube/data-stream-test/1";
        let client = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
            .bind_addr("127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap())
            .unwrap()
            .bind()
            .await
            .unwrap();
        let server = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
            .alpns(vec![TEST_ALPN.to_vec()])
            .transport_config(
                iroh::endpoint::QuicTransportConfig::builder()
                    .stream_receive_window(96_000u32.into())
                    .build(),
            )
            .bind_addr("127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap())
            .unwrap()
            .bind()
            .await
            .unwrap();
        let addr = server.bound_sockets()[0];
        let (outgoing, incoming) = tokio::join!(
            client.connect(
                iroh::EndpointAddr::new(server.id()).with_ip_addr(addr),
                TEST_ALPN
            ),
            async { server.accept().await.unwrap().await.unwrap() }
        );
        (client, server, outgoing.unwrap(), incoming)
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn bootstrap_larger_than_stream_credit_drains_under_observation() {
        let (client, server, outgoing, incoming) = quic_pair().await;
        let mut sender = DataStream::open(&outgoing).await.unwrap();
        let monitor = sender.send.delivery_monitor().unwrap();
        let payload = vec![0x55; 3 * 1024 * 1024];
        let initial = monitor.progress().unwrap().2;
        assert!(initial < payload.len() as u64);
        let send = async {
            sender.send.write_raw(&payload).await.unwrap();
            let (accepted, ack, credit) = monitor.progress().unwrap();
            assert_eq!(accepted, payload.len() as u64);
            assert!(ack <= accepted && credit > initial);
            sender.finish().unwrap();
        };
        let drain = async {
            let mut stream = DataStream::accept(&incoming).await.unwrap();
            let mut chunk = [0u8; 8192];
            for expected in payload.chunks(chunk.len()) {
                stream.recv.read_raw_exact(&mut chunk).await.unwrap();
                assert_eq!(&chunk[..], expected);
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(15), async { tokio::join!(send, drain) })
            .await
            .unwrap();
        tokio::join!(client.close(), server.close());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn wait_until_sent_after_finish_observes_quic_ack_and_peer_stop() {
        let (client, server, outgoing, incoming) = quic_pair().await;

        // Case 1: peer stops the receive half before draining -> wait_until_sent must error.
        let (mut sender, mut receiver) = tokio::join!(
            async {
                let mut stream = DataStream::open(&outgoing).await.unwrap();
                stream.write_control(&"begin-paste-stop").await.unwrap();
                stream
            },
            async { DataStream::accept(&incoming).await.unwrap() }
        );
        receiver.cancel();
        // Wait for STOP_SENDING before finish can send a FIN.
        let Some(Writer::Quic(wire)) = &sender.send.inner else {
            panic!("expected an open QUIC send stream");
        };
        let stop_code = tokio::time::timeout(Duration::from_secs(5), wire.stopped())
            .await
            .expect("peer cancellation must reach the sender")
            .unwrap();
        assert_eq!(stop_code, Some(1u32.into()));
        sender.finish().unwrap();
        let err = tokio::time::timeout(Duration::from_secs(5), sender.wait_until_sent())
            .await
            .expect("stopped stream must wake wait_until_sent")
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted);

        // Case 2: peer drains to EOF -> wait_until_sent completes with Ok(()).
        let (sender_ok, receiver_ok) = tokio::join!(
            async {
                let mut stream = DataStream::open(&outgoing).await.unwrap();
                stream.write_control(&"begin-paste-ack").await.unwrap();
                let monitor = stream.send.delivery_monitor().unwrap();
                let (accepted, acknowledged, credit) = monitor.progress().unwrap();
                assert_eq!(stream.send.delivery_progress().unwrap().0, accepted);
                assert!(accepted > 0 && acknowledged <= accepted && credit >= accepted);
                stream.finish().unwrap();
                stream
            },
            async {
                let mut stream = DataStream::accept(&incoming).await.unwrap();
                let payload: String = stream.read_control().await.unwrap();
                assert_eq!(payload, "begin-paste-ack");
                assert!(stream.read_chunk_or_end().await.unwrap().is_none());
                stream
            }
        );
        tokio::time::timeout(Duration::from_secs(5), sender_ok.wait_until_sent())
            .await
            .expect("peer ack must complete wait_until_sent")
            .unwrap();
        drop(receiver_ok);

        outgoing.close(0u32.into(), b"done");
        incoming.close(0u32.into(), b"done");
        client.close().await;
        server.close().await;
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn write_raw_pair_coalesces_reuses_and_shrinks_oversized_scratch() {
        let (stream, mut outbound, _peer) = DataStream::local(64 * 1024);
        let (mut writer, _reader) = stream.split();
        let big_body = vec![0x5a; RAW_SCRATCH_MAX_CAPACITY + 64];

        let expected: Vec<u8> = [
            &b"HEAD1"[..],
            &[0x11; 256][..],
            &b"HD"[..],
            &b"small"[..],
            &b"EMPTY_BODY"[..],
            &b"EMPTY_HEAD"[..],
            &b"GIANT"[..],
            &big_body[..],
            &b"TAIL"[..],
            &b"ok"[..],
        ]
        .concat();

        let send = async {
            writer.write_raw_pair(b"HEAD1", &[0x11; 256]).await.unwrap();
            let cap = writer.raw_scratch_capacity();
            assert!(cap >= 5 + 256 && cap <= RAW_SCRATCH_MAX_CAPACITY);

            writer.write_raw_pair(b"HD", b"small").await.unwrap();
            assert_eq!(writer.raw_scratch_capacity(), cap);

            writer.write_raw_pair(b"EMPTY_BODY", &[]).await.unwrap();
            assert_eq!(writer.raw_scratch_capacity(), cap);

            writer.write_raw_pair(&[], b"EMPTY_HEAD").await.unwrap();
            assert_eq!(writer.raw_scratch_capacity(), cap);

            writer.write_raw_pair(b"GIANT", &big_body).await.unwrap();
            assert_eq!(writer.raw_scratch_capacity(), 0);

            writer.write_raw_pair(b"TAIL", b"ok").await.unwrap();
            let tail_cap = writer.raw_scratch_capacity();
            assert!(tail_cap >= 6 && tail_cap <= RAW_SCRATCH_MAX_CAPACITY);

            writer.finish().unwrap();
            assert_eq!(writer.raw_scratch_capacity(), 0);
            assert_eq!(
                writer.write_raw_pair(b"a", b"b").await.unwrap_err().kind(),
                io::ErrorKind::BrokenPipe
            );
        };
        let drain = async {
            let mut wire = Vec::with_capacity(expected.len());
            outbound.read_to_end(&mut wire).await.unwrap();
            wire
        };

        let ((), wire) = tokio::join!(send, drain);
        assert_eq!(wire, expected);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn write_raw_pair_clamps_growth_at_max_capacity_and_shrinks_after_cancel() {
        let (stream, mut outbound, _peer) = DataStream::local(64 * 1024);
        let (mut writer, _reader) = stream.split();
        let body_1m = vec![0x22; 1024 * 1024 + 64];
        let body_1_25m = vec![0x33; 1280 * 1024];
        let body_1_75m = vec![0x44; 1792 * 1024];

        let send = async {
            writer.write_raw_pair(b"A", &body_1m).await.unwrap();
            let cap1 = writer.raw_scratch_capacity();
            assert!(cap1 >= 1 + body_1m.len() && cap1 <= RAW_SCRATCH_MAX_CAPACITY);

            writer.write_raw_pair(b"B", &body_1_25m).await.unwrap();
            assert_eq!(writer.raw_scratch_capacity(), RAW_SCRATCH_MAX_CAPACITY);

            writer.write_raw_pair(b"C", &body_1_75m).await.unwrap();
            assert_eq!(writer.raw_scratch_capacity(), RAW_SCRATCH_MAX_CAPACITY);

            writer.finish().unwrap();
        };
        let drain = async {
            let mut wire = Vec::new();
            outbound.read_to_end(&mut wire).await.unwrap();
            wire.len()
        };
        let ((), total_read) = tokio::join!(send, drain);
        assert_eq!(total_read, 3 + body_1m.len() + body_1_25m.len() + body_1_75m.len());

        // A cancelled `.await` on an oversized write must still shrink on the next call.
        let (stream, mut outbound, _peer) = DataStream::local(64);
        let (mut writer, _reader) = stream.split();
        let big_body = vec![0x77; RAW_SCRATCH_MAX_CAPACITY + 128];
        tokio::select! {
            biased;
            res = writer.write_raw_pair(b"GIANT", &big_body) => {
                panic!("expected backpressure on 64-byte duplex pipe, got {res:?}");
            }
            _ = tokio::task::yield_now() => {}
        }
        assert!(writer.raw_scratch_capacity() > RAW_SCRATCH_MAX_CAPACITY);

        let send_small = async {
            writer.write_raw_pair(b"SM", b"ok").await.unwrap();
            let cap = writer.raw_scratch_capacity();
            assert!(cap >= 4 && cap <= RAW_SCRATCH_MAX_CAPACITY);
            writer.finish().unwrap();
        };
        let drain_small = async {
            let mut wire = Vec::new();
            outbound.read_to_end(&mut wire).await.unwrap();
        };
        tokio::join!(send_small, drain_small);
    }
}

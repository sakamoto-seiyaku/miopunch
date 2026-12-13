//! Member file operations use the same retained byte channel as TCP and terminal.
//! File records and saved receipts travel on its ordinary application direction.
use std::{
    collections::BTreeMap,
    future::Future,
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use iroh::EndpointId;
use n0_future::time::{Instant, timeout};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::sync::{mpsc, watch};
use tokio_util::bytes::{BufMut, Bytes, BytesMut};
use tokio_util::sync::CancellationToken;

use crate::{
    business_channel::{
        BusinessChannel, ChannelClass, ChannelContext, ChannelError, ChannelFailure, ChannelReader,
        ChannelTransport, ChannelWriter, OpenBusy, OpenReceiptLost, RecoveryExpired,
    },
    channel_stream::{ChannelStream, REPLACE_CARRIER, ReplacementDenied, ReplacementSlot},
    data_stream::{CHUNK_BYTES, DataReader, DataStream, DataWriter, decode_control},
    forwarding::{ChannelOrigin, ChannelReady, ChannelRequest},
    transport_flow::{FlowEnd, classify_error},
};

use super::{FileError, FileTransport, stop_error};

/// Direct raw-stream body chunk size on a member `BusinessChannel` (256 KiB).
pub const FILE_BODY_CHUNK_BYTES: usize = 256 * 1024;
const STREAM_IDLE: Duration = Duration::from_secs(60);
const RECOVERY_IDLE_MARGIN: Duration = Duration::from_secs(15);
const CONTROL_BYTES: usize = 4096;

/// Ensure direct-channel IO idle timeout always exceeds the channel recovery
/// window so a transient disconnect within `recovery_ms` never trips an early
/// application timeout.
fn channel_idle_timeout(budget: &ChannelContext) -> Duration {
    let recovery = Duration::from_millis(budget.policy.recovery_ms);
    STREAM_IDLE.max(recovery.saturating_add(RECOVERY_IDLE_MARGIN))
}

pub(crate) fn default_body_mode(purpose: Purpose) -> BodyMode {
    match purpose {
        Purpose::Transfer => BodyMode::RawStream,
        Purpose::CheckSender => BodyMode::Framed,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BodyMode {
    #[default]
    Framed,
    RawStream,
}

impl BodyMode {
    fn is_framed(&self) -> bool {
        *self == Self::Framed
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Purpose {
    #[default]
    Transfer,
    CheckSender,
}

impl Purpose {
    fn is_transfer(&self) -> bool {
        *self == Self::Transfer
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Open {
    #[serde(flatten)]
    request: ChannelRequest,
    #[serde(default, skip_serializing_if = "Purpose::is_transfer")]
    purpose: Purpose,
    #[serde(default, skip_serializing_if = "BodyMode::is_framed")]
    body: BodyMode,
}

#[derive(Default)]
struct PendingRecord {
    length: [u8; 4],
    length_read: usize,
    bytes: Option<Vec<u8>>,
    bytes_read: usize,
}

enum WriterInner {
    Data(DataWriter),
    Channel(ChannelWriter),
}

enum ReaderInner {
    Data(DataReader),
    Channel(ChannelReader, PendingRecord),
}

/// Application stream for file transfers: either a scoped/legacy `DataStream`
/// or direct `ChannelWriter`/`ChannelReader` handles backed by `BusinessChannel`
/// without an intermediate `DuplexStream` or 64 KiB body framing layer.
pub struct FileStream {
    writer: FileWriter,
    reader: FileReader,
}

pub struct FileWriter {
    inner: WriterInner,
    body: BodyMode,
    idle_timeout: Duration,
}

pub struct FileReader {
    inner: ReaderInner,
    body: BodyMode,
    idle_timeout: Duration,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PrefixProgress {
    verified_prefix: u64,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Preparation {
    Reply(super::Reply),
    Progress(PrefixProgress),
}

impl FileStream {
    /// Negotiated resume only. This is a liveness signal, never a durable
    /// offset, a Ready, or permission to truncate the receiver's object.
    pub async fn report_verified_prefix(&mut self, verified_prefix: u64) -> io::Result<()> {
        self.write_control(&PrefixProgress { verified_prefix })
            .await
    }

    /// Read the initial response under the usual per-record idle timeout.
    /// Require at least 1 MiB of new readback per notice (except the end),
    /// at most 4096 notices, and never accept a Ready behind the readback.
    pub async fn read_preparation(&mut self, size: u64) -> io::Result<super::Reply> {
        let mut previous = 0;
        let minimum = size.div_ceil(4096).max(1024 * 1024);
        loop {
            match self.read_control::<Preparation>().await? {
                Preparation::Reply(reply) => {
                    let ready = match &reply {
                        super::Reply::Ready { offset } => Some(*offset),
                        super::Reply::TreeReady { received, .. } => Some(*received),
                        _ => None,
                    };
                    if ready.is_some_and(|offset| offset < previous || offset > size) {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    return Ok(reply);
                }
                Preparation::Progress(PrefixProgress { verified_prefix }) => {
                    if verified_prefix <= previous
                        || verified_prefix > size
                        || (verified_prefix != size && verified_prefix - previous < minimum)
                    {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    previous = verified_prefix;
                }
            }
        }
    }

    pub fn from_data(stream: DataStream) -> Self {
        let (writer, reader) = stream.split();
        Self {
            writer: FileWriter {
                inner: WriterInner::Data(writer),
                body: BodyMode::Framed,
                idle_timeout: STREAM_IDLE,
            },
            reader: FileReader {
                inner: ReaderInner::Data(reader),
                body: BodyMode::Framed,
                idle_timeout: STREAM_IDLE,
            },
        }
    }

    pub(crate) fn from_channel(
        writer: ChannelWriter,
        reader: ChannelReader,
        body: BodyMode,
        idle_timeout: Duration,
    ) -> Self {
        Self {
            writer: FileWriter {
                inner: WriterInner::Channel(writer),
                body,
                idle_timeout,
            },
            reader: FileReader {
                inner: ReaderInner::Channel(reader, PendingRecord::default()),
                body,
                idle_timeout,
            },
        }
    }

    pub fn body_mode(&self) -> BodyMode {
        self.writer.body
    }

    pub fn split(self) -> (FileWriter, FileReader) {
        (self.writer, self.reader)
    }

    pub async fn write_control<T: Serialize>(&mut self, value: &T) -> io::Result<()> {
        self.writer.write_control(value).await
    }

    pub async fn write_body_chunk(&mut self, bytes: Vec<u8>) -> io::Result<()> {
        self.writer.write_body_chunk(bytes).await
    }

    pub async fn write_body_end(&mut self) -> io::Result<()> {
        self.writer.write_body_end().await
    }

    pub fn finish(&mut self) -> io::Result<()> {
        self.writer.finish()
    }

    pub async fn read_control<T: DeserializeOwned>(&mut self) -> io::Result<T> {
        self.reader.read_control().await
    }

    pub(crate) async fn read_body_chunk(&mut self, max_bytes: usize) -> io::Result<Vec<u8>> {
        self.reader.read_body_chunk(max_bytes).await
    }

    pub(crate) async fn read_body_end(&mut self) -> io::Result<()> {
        self.reader.read_body_end().await
    }
}

fn encode_framed_bytes(payload: &[u8]) -> Bytes {
    let mut buf = BytesMut::with_capacity(4 + payload.len());
    buf.put_u32(payload.len() as u32);
    buf.extend_from_slice(payload);
    buf.freeze()
}

impl FileWriter {
    pub fn body_mode(&self) -> BodyMode {
        self.body
    }

    pub async fn write_control<T: Serialize>(&mut self, value: &T) -> io::Result<()> {
        match &mut self.inner {
            WriterInner::Data(writer) => writer.write_control(value).await,
            WriterInner::Channel(writer) => {
                let bytes = serde_json::to_vec(value)
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
                if bytes.len() > CONTROL_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "control record exceeds limit",
                    ));
                }
                timeout(
                    self.idle_timeout,
                    writer.write_bytes(encode_framed_bytes(&bytes)),
                )
                .await
                .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
            }
        }
    }

    pub async fn write_body_chunk(&mut self, bytes: Vec<u8>) -> io::Result<()> {
        match (&mut self.inner, self.body) {
            (WriterInner::Channel(writer), BodyMode::RawStream) => {
                if bytes.is_empty() {
                    return Ok(());
                }
                timeout(self.idle_timeout, writer.write_bytes(Bytes::from(bytes)))
                    .await
                    .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
            }
            (WriterInner::Channel(writer), BodyMode::Framed) => {
                if bytes.len() > CHUNK_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "record exceeds chunk size",
                    ));
                }
                timeout(
                    self.idle_timeout,
                    writer.write_bytes(encode_framed_bytes(&bytes)),
                )
                .await
                .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
            }
            (WriterInner::Data(writer), _) => writer.write_chunk(&bytes).await,
        }
    }

    pub async fn write_body_end(&mut self) -> io::Result<()> {
        match (&mut self.inner, self.body) {
            (WriterInner::Channel(_), BodyMode::RawStream) => Ok(()),
            (WriterInner::Channel(writer), BodyMode::Framed) => timeout(
                self.idle_timeout,
                writer.write_bytes(encode_framed_bytes(&[])),
            )
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?,
            (WriterInner::Data(writer), _) => writer.write_chunk(&[]).await,
        }
    }

    pub fn finish(&mut self) -> io::Result<()> {
        match &mut self.inner {
            WriterInner::Data(writer) => writer.finish(),
            WriterInner::Channel(writer) => writer.finish(),
        }
    }
}

async fn read_channel_frame_without_timeout(
    reader: &mut ChannelReader,
    pending: &mut PendingRecord,
    limit: usize,
) -> io::Result<Option<Vec<u8>>> {
    while pending.length_read < 4 {
        let count = reader
            .read(&mut pending.length[pending.length_read..])
            .await?;
        if count == 0 {
            return if pending.length_read == 0 {
                Ok(None)
            } else {
                Err(io::ErrorKind::UnexpectedEof.into())
            };
        }
        pending.length_read += count;
    }
    let length = u32::from_be_bytes(pending.length) as usize;
    if length > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "record exceeds frame limit",
        ));
    }
    let bytes = pending.bytes.get_or_insert_with(|| vec![0; length]);
    while pending.bytes_read < length {
        let count = reader.read(&mut bytes[pending.bytes_read..]).await?;
        if count == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        pending.bytes_read += count;
    }
    let bytes = pending.bytes.take().expect("frame allocated");
    pending.length_read = 0;
    pending.bytes_read = 0;
    Ok(Some(bytes))
}

impl FileReader {
    pub async fn read_control<T: DeserializeOwned>(&mut self) -> io::Result<T> {
        match &mut self.inner {
            ReaderInner::Data(reader) => reader.read_control().await,
            ReaderInner::Channel(reader, pending) => {
                let bytes = timeout(
                    self.idle_timeout,
                    read_channel_frame_without_timeout(reader, pending, CONTROL_BYTES),
                )
                .await
                .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??
                .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?;
                decode_control(&bytes)
            }
        }
    }

    pub async fn read_control_without_timeout<T: DeserializeOwned>(
        &mut self,
    ) -> io::Result<Option<T>> {
        let record = match &mut self.inner {
            ReaderInner::Data(reader) => reader.read_chunk_without_timeout().await?,
            ReaderInner::Channel(reader, pending) => {
                read_channel_frame_without_timeout(reader, pending, CONTROL_BYTES).await?
            }
        };
        record.map(|bytes| decode_control(&bytes)).transpose()
    }

    pub(crate) async fn read_body_chunk(&mut self, max_bytes: usize) -> io::Result<Vec<u8>> {
        match (&mut self.inner, self.body) {
            (ReaderInner::Channel(reader, _), BodyMode::RawStream) => {
                let Some(bytes) = timeout(self.idle_timeout, reader.read_ready(max_bytes))
                    .await
                    .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??
                else {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                };
                Ok(bytes)
            }
            (ReaderInner::Channel(reader, pending), BodyMode::Framed) => timeout(
                self.idle_timeout,
                read_channel_frame_without_timeout(reader, pending, CHUNK_BYTES),
            )
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??
            .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof)),
            (ReaderInner::Data(reader), _) => reader.read_chunk().await,
        }
    }

    pub(crate) async fn read_body_end(&mut self) -> io::Result<()> {
        match (&mut self.inner, self.body) {
            (ReaderInner::Channel(reader, _), BodyMode::RawStream) => {
                match timeout(self.idle_timeout, reader.read_ready(1)).await {
                    Ok(Ok(None)) => Ok(()),
                    Ok(Ok(Some(_))) => Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unexpected trailing bytes after raw body",
                    )),
                    Ok(Err(error)) => Err(error),
                    Err(_) => Err(io::Error::from(io::ErrorKind::TimedOut)),
                }
            }
            (ReaderInner::Channel(reader, pending), BodyMode::Framed) => {
                let bytes = timeout(
                    self.idle_timeout,
                    read_channel_frame_without_timeout(reader, pending, CHUNK_BYTES),
                )
                .await
                .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??
                .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?;
                if !bytes.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "expected end-of-body record",
                    ));
                }
                Ok(())
            }
            (ReaderInner::Data(reader), _) => {
                let bytes = reader.read_chunk().await?;
                if !bytes.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "expected end-of-body record",
                    ));
                }
                Ok(())
            }
        }
    }
}

// Keep file-specific terminal causes outside the carrier's 0..=3 codes.
const FILE_STOP: u32 = 16;
const FILE_END: u32 = FILE_STOP + 2;

pub fn member_stop_code(code: u32) -> u32 {
    FILE_STOP + code
}

pub type Carrier<T> = (T, ChannelStream, ChannelRequest);

struct Physical<T>(T);
impl<T: ChannelTransport> ChannelTransport for Physical<T> {
    fn network_interrupted(&self) -> bool {
        self.0.network_interrupted()
    }

    fn application_stop(&self, code: u64) -> bool {
        code == u64::from(FILE_END) || file_error(code).is_some()
    }
}

fn file_error(code: u64) -> Option<FileError> {
    code.checked_sub(u64::from(FILE_STOP)).and_then(stop_error)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum End {
    Closed,
    Interrupted,
    Failed(FileError),
}

impl End {
    fn error(self) -> Option<FileError> {
        match self {
            Self::Failed(error) => Some(error),
            Self::Closed | Self::Interrupted => None,
        }
    }
}

fn failure(error: &ChannelFailure) -> Option<End> {
    if let Some(error) = error.downcast_ref::<FileError>() {
        return Some(End::Failed(*error));
    }
    if error.is::<OpenBusy>() {
        return Some(End::Failed(FileError::Busy));
    }
    if error.is::<RecoveryExpired>() {
        return Some(End::Interrupted);
    }
    let io = error
        .downcast_ref::<io::Error>()
        .or_else(|| error.downcast_ref::<OpenReceiptLost>().map(|lost| &lost.0))?;
    match classify_error(io) {
        FlowEnd::AdmissionDenied => Some(End::Failed(FileError::AccessRevoked)),
        // FILE_END can arrive instead of an opening receipt. Do not retry it.
        FlowEnd::PeerStop(code) if code == u64::from(FILE_END) => Some(End::Interrupted),
        FlowEnd::PeerStop(code) => file_error(code).map(End::Failed),
        _ if io.kind() == io::ErrorKind::PermissionDenied => Some(End::Failed(FileError::Rejected)),
        _ => None,
    }
}

fn opening_failure(error: ChannelFailure) -> FileError {
    failure(&error)
        .and_then(End::error)
        .unwrap_or(FileError::Interrupted)
}

pub enum FileFlow<T> {
    Scoped(T),
    Member(Arc<Active<T>>),
}

pub struct Active<T> {
    current: Mutex<T>,
    id: String,
    replacements: AtomicU64,
    channel: Arc<BusinessChannel>,
    ended: watch::Sender<Option<End>>,
    // Serializes replacement with local stop so a revoked transport cannot be
    // installed during the interval between a check and switching carriers.
    stopped: Mutex<Option<u32>>,
    cancel: CancellationToken,
    block_replacement: AtomicBool,
}

impl<T: Clone> Clone for FileFlow<T> {
    fn clone(&self) -> Self {
        match self {
            Self::Scoped(transport) => Self::Scoped(transport.clone()),
            Self::Member(active) => Self::Member(active.clone()),
        }
    }
}

impl<T: FileTransport> Active<T> {
    fn new(transport: T, budget: Arc<ChannelContext>, id: String, purpose: Purpose) -> Arc<Self> {
        let (ended, _) = watch::channel(None);
        Arc::new(Self {
            current: Mutex::new(transport),
            id,
            replacements: AtomicU64::new(0),
            channel: Arc::new(match purpose {
                Purpose::Transfer => BusinessChannel::file_transfer(budget),
                Purpose::CheckSender => BusinessChannel::new(budget, ChannelClass::File),
            }),
            ended,
            stopped: Mutex::new(None),
            cancel: CancellationToken::new(),
            block_replacement: AtomicBool::new(false),
        })
    }

    fn attach(&self, transport: T) -> Result<(), ChannelFailure> {
        let stopped = self.stopped.lock().unwrap();
        if let Some(code) = *stopped {
            transport.abort(code, b"file task stopped");
            return Err(file_error(u64::from(code))
                .unwrap_or(FileError::Interrupted)
                .into());
        }
        *self.current.lock().unwrap() = transport;
        self.replacements.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn stop_reason(&self) -> ChannelFailure {
        self.stopped
            .lock()
            .unwrap()
            .and_then(|code| file_error(u64::from(code)))
            .unwrap_or(FileError::Interrupted)
            .into()
    }

    fn complete(&self, outcome: Result<(), ChannelFailure>) {
        let stop = *self.stopped.lock().unwrap();
        let end = outcome
            .as_ref()
            .err()
            .and_then(failure)
            .unwrap_or(End::Closed);
        let end = match (end, stop.and_then(|code| file_error(u64::from(code)))) {
            (End::Closed | End::Interrupted, Some(reason)) => End::Failed(reason),
            _ => end,
        };
        self.ended.send_replace(Some(end));
    }
}

impl<T: FileTransport> FileTransport for FileFlow<T> {
    fn status(&self) -> serde_json::Value {
        match self {
            Self::Scoped(transport) => transport.status(),
            Self::Member(active) => {
                let mut status = active.current.lock().unwrap().status();
                status["channel_id"] = active.id.clone().into();
                status["channel_carrier_replacements"] =
                    active.replacements.load(Ordering::Relaxed).into();
                status["channel_unconfirmed_bytes"] = active.channel.unconfirmed_bytes().into();
                status
            }
        }
    }

    fn abort(&self, code: u32, reason: &[u8]) {
        match self {
            Self::Scoped(transport) => transport.abort(code, reason),
            Self::Member(active) => {
                let code = member_stop_code(code);
                let mut stopped = active.stopped.lock().unwrap();
                if stopped.is_none() {
                    *stopped = Some(code);
                    active.current.lock().unwrap().abort(code, reason);
                    active.cancel.cancel();
                }
            }
        }
    }

    fn peer_error(&self) -> Option<FileError> {
        match self {
            Self::Scoped(transport) => transport.peer_error(),
            Self::Member(active) => active.ended.borrow().and_then(End::error).or_else(|| {
                active
                    .current
                    .lock()
                    .unwrap()
                    .peer_stop()
                    .and_then(file_error)
            }),
        }
    }

    async fn closed(&self) {
        match self {
            Self::Scoped(transport) => transport.closed().await,
            Self::Member(active) => {
                let mut ended = active.ended.subscribe();
                let _ = ended.wait_for(Option::is_some).await;
            }
        }
    }

    fn cut_carrier(&self, permanent: bool) {
        match self {
            Self::Scoped(transport) => transport.cut_carrier(permanent),
            Self::Member(active) => {
                if permanent {
                    active.block_replacement.store(true, Ordering::Release);
                }
                active
                    .current
                    .lock()
                    .unwrap()
                    .abort(REPLACE_CARRIER, b"file carrier cut");
            }
        }
    }

    fn finally_interrupted(&self) -> bool {
        matches!(self, Self::Member(active) if *active.ended.borrow() == Some(End::Interrupted))
    }

    fn member_file(&self) -> bool {
        matches!(self, Self::Member(_))
    }
}

/// The two halves of the application stream keep their identities while
/// this task replaces carriers. Only the reserved control stream carries Open.
pub async fn open<T, F, Reconnect>(
    carrier: Carrier<T>,
    budget: Arc<ChannelContext>,
    deadline: Instant,
    purpose: Purpose,
    reconnect: Reconnect,
) -> Result<(FileFlow<T>, FileStream), FileError>
where
    T: FileTransport + ChannelTransport,
    F: Future<Output = Result<Carrier<T>, ChannelFailure>> + Locality + 'static,
    Reconnect: FnMut(Instant, ChannelRequest) -> F + Locality + 'static,
{
    open_with_body(
        carrier,
        budget,
        deadline,
        purpose,
        default_body_mode(purpose),
        reconnect,
    )
    .await
}

#[cfg(feature = "nat-lab-test-hooks")]
pub async fn open_framed<T, F, Reconnect>(
    (mut transport, mut stream, mut request): Carrier<T>,
    budget: Arc<ChannelContext>,
    deadline: Instant,
    purpose: Purpose,
    mut reconnect: Reconnect,
) -> Result<(FileFlow<T>, DataStream), FileError>
where
    T: FileTransport + ChannelTransport,
    F: Future<Output = Result<Carrier<T>, ChannelFailure>> + Locality + 'static,
    Reconnect: FnMut(Instant, ChannelRequest) -> F + Locality + 'static,
{
    let body = BodyMode::Framed;
    let pair = loop {
        match stream
            .open_file(
                &Open {
                    request: request.clone(),
                    purpose,
                    body,
                },
                Some(deadline),
            )
            .await
        {
            Ok(pair) => break pair,
            Err(error) if error.is::<OpenReceiptLost>() && failure(&error).is_none() => {
                (transport, stream, request) = reconnect(deadline, request)
                    .await
                    .map_err(opening_failure)?;
            }
            Err(error) => return Err(opening_failure(error)),
        }
    };
    let active = Active::new(transport.clone(), budget, request.id.clone(), purpose);
    let (application, read, write) = DataStream::local(CHUNK_BYTES);
    let runner = active.clone();
    spawn(async move {
        let active = runner;
        let mut pair = pair;
        let network = async {
            loop {
                match active
                    .channel
                    .carry(pair, &Physical(transport.clone()))
                    .await
                {
                    Ok(()) => return Ok(()),
                    Err(ChannelError::Business(error)) => return Err(error.into()),
                    Err(ChannelError::RecoveryExpired) => return Err(RecoveryExpired.into()),
                    Err(ChannelError::NetworkInterrupted) => {}
                }
                let at = active.channel.begin_recovery();
                if active.block_replacement.load(Ordering::Acquire) {
                    n0_future::time::sleep(remaining(at)).await;
                    return Err(RecoveryExpired.into());
                }
                loop {
                    let result = timeout(remaining(at), reconnect(at, request))
                        .await
                        .map_err(|_| RecoveryExpired)?;
                    let (next, incoming, next_request) = match result {
                        Ok(next) => next,
                        Err(error) if failure(&error).is_some() => return Err(error),
                        Err(_) => return Err(RecoveryExpired.into()),
                    };
                    request = next_request;
                    match incoming
                        .open_file(
                            &Open {
                                request: request.clone(),
                                purpose,
                                body,
                            },
                            Some(at),
                        )
                        .await
                    {
                        Ok(incoming) => {
                            active.attach(next.clone())?;
                            (transport, pair) = (next, incoming);
                            break;
                        }
                        Err(error) if failure(&error).is_some() => return Err(error),
                        Err(error) if error.is::<OpenReceiptLost>() => continue,
                        Err(_) => return Err(RecoveryExpired.into()),
                    }
                }
            }
        };
        let outcome = tokio::select! {
            outcome = active.channel.run(read, write, network) => outcome,
            _ = active.cancel.cancelled() => Err(active.stop_reason()),
        };
        active.complete(outcome);
    });
    Ok((FileFlow::Member(active), application))
}

async fn open_with_body<T, F, Reconnect>(
    (mut transport, mut stream, mut request): Carrier<T>,
    budget: Arc<ChannelContext>,
    deadline: Instant,
    purpose: Purpose,
    body: BodyMode,
    mut reconnect: Reconnect,
) -> Result<(FileFlow<T>, FileStream), FileError>
where
    T: FileTransport + ChannelTransport,
    F: Future<Output = Result<Carrier<T>, ChannelFailure>> + Locality + 'static,
    Reconnect: FnMut(Instant, ChannelRequest) -> F + Locality + 'static,
{
    let pair = loop {
        match stream
            .open_file(
                &Open {
                    request: request.clone(),
                    purpose,
                    body,
                },
                Some(deadline),
            )
            .await
        {
            Ok(pair) => break pair,
            Err(error) if error.is::<OpenReceiptLost>() && failure(&error).is_none() => {
                (transport, stream, request) = reconnect(deadline, request)
                    .await
                    .map_err(opening_failure)?;
            }
            Err(error) => return Err(opening_failure(error)),
        }
    };
    let idle_timeout = channel_idle_timeout(&budget);
    let active = Active::new(transport.clone(), budget, request.id.clone(), purpose);
    let (writer, reader) = BusinessChannel::direct_io(active.channel.clone());
    let application = FileStream::from_channel(writer, reader, body, idle_timeout);
    let runner = active.clone();
    spawn(async move {
        let active = runner;
        let mut pair = pair;
        let network = async {
            loop {
                match active
                    .channel
                    .carry(pair, &Physical(transport.clone()))
                    .await
                {
                    Ok(()) => return Ok(()),
                    Err(ChannelError::Business(error)) => return Err(error.into()),
                    Err(ChannelError::RecoveryExpired) => return Err(RecoveryExpired.into()),
                    Err(ChannelError::NetworkInterrupted) => {}
                }
                let at = active.channel.begin_recovery();
                if active.block_replacement.load(Ordering::Acquire) {
                    n0_future::time::sleep(remaining(at)).await;
                    return Err(RecoveryExpired.into());
                }
                loop {
                    let result = timeout(remaining(at), reconnect(at, request))
                        .await
                        .map_err(|_| RecoveryExpired)?;
                    let (next, incoming, next_request) = match result {
                        Ok(next) => next,
                        Err(error) if failure(&error).is_some() => return Err(error),
                        Err(_) => return Err(RecoveryExpired.into()),
                    };
                    request = next_request;
                    match incoming
                        .open_file(
                            &Open {
                                request: request.clone(),
                                purpose,
                                body,
                            },
                            Some(at),
                        )
                        .await
                    {
                        Ok(incoming) => {
                            active.attach(next.clone())?;
                            (transport, pair) = (next, incoming);
                            break;
                        }
                        Err(error) if failure(&error).is_some() => return Err(error),
                        Err(error) if error.is::<OpenReceiptLost>() => continue,
                        Err(_) => return Err(RecoveryExpired.into()),
                    }
                }
            }
        };
        let outcome = tokio::select! {
            outcome = active.channel.run_direct(network) => outcome,
            _ = active.cancel.cancelled() => Err(active.stop_reason()),
        };
        active.complete(outcome);
    });
    Ok((FileFlow::Member(active), application))
}

fn remaining(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

#[cfg(not(target_arch = "wasm32"))]
pub trait Locality: Send {}
#[cfg(not(target_arch = "wasm32"))]
impl<T: Send> Locality for T {}
#[cfg(target_arch = "wasm32")]
pub trait Locality {}
#[cfg(target_arch = "wasm32")]
impl<T> Locality for T {}

#[cfg(not(target_arch = "wasm32"))]
fn spawn(task: impl Future<Output = ()> + Send + 'static) {
    tokio::spawn(task);
}

#[cfg(target_arch = "wasm32")]
fn spawn(task: impl Future<Output = ()> + 'static) {
    wasm_bindgen_futures::spawn_local(task);
}

type Key = (EndpointId, String);
type Incoming<T> = (T, ChannelStream);

pub struct FileChannels<T>(Mutex<BTreeMap<Key, Attachment<T>>>);

impl<T> Default for FileChannels<T> {
    fn default() -> Self {
        Self(Mutex::new(BTreeMap::new()))
    }
}

struct Attachment<T> {
    purpose: Purpose,
    body: BodyMode,
    replacements: ReplacementSlot<Incoming<T>>,
    active: Arc<Active<T>>,
}

struct Registration<T> {
    channels: Arc<FileChannels<T>>,
    key: Key,
}

impl<T> Drop for Registration<T> {
    fn drop(&mut self) {
        self.channels.0.lock().unwrap().remove(&self.key);
    }
}

impl<T: FileTransport + ChannelTransport> FileChannels<T> {
    pub fn stop_receivers(&self, reason: FileError, denied: impl Fn(EndpointId, Purpose) -> bool) {
        let receivers = self.0.lock().unwrap();
        for ((peer, _), attachment) in receivers.iter() {
            if denied(*peer, attachment.purpose) {
                FileFlow::Member(attachment.active.clone())
                    .abort(super::stop_code(reason), b"file receive stopped");
            }
        }
    }

    pub async fn serve(
        self: &Arc<Self>,
        peer: EndpointId,
        origin: ChannelOrigin,
        transport: T,
        mut stream: ChannelStream,
        budget: Arc<ChannelContext>,
        authorize: impl Fn(Purpose, bool) -> Result<(), FileError>,
        application: impl AsyncFnOnce(Purpose, FileFlow<T>, FileStream),
    ) {
        let Ok(Open {
            request,
            purpose,
            body,
        }) = stream.control.read_control::<Open>().await
        else {
            return;
        };
        if stream.attempt.matches(&request).is_err() {
            let _ = stream.finish_open(ChannelReady::Rejected).await;
            return;
        }
        if let Err(reason) = authorize(purpose, request.resume) {
            stream
                .fence
                .abort(member_stop_code(super::stop_code(reason)));
            return;
        }
        let key = (peer, request.id.clone());
        let idle_timeout = channel_idle_timeout(&budget);
        match self.reserve(&key, origin, &request, purpose, body, &transport, budget) {
            Ok(Accept::Replace(slot)) => {
                slot.send((transport, stream));
            }
            Ok(Accept::New(active, replacements)) => {
                let _registration = Registration {
                    channels: self.clone(),
                    key,
                };
                let (writer, reader) = BusinessChannel::direct_io(active.channel.clone());
                let records = FileStream::from_channel(writer, reader, body, idle_timeout);
                let drive = async {
                    let network = active.channel.serve_provider(
                        (Physical(transport), stream),
                        replacements,
                        RecoveryExpired,
                        |next| {
                            active.attach(next.clone())?;
                            Ok(Physical(next))
                        },
                        async |_| Ok(()),
                    );
                    let outcome = active
                        .channel
                        .run_direct(async {
                            tokio::select! { biased;
                                _ = active.cancel.cancelled() => Err(active.stop_reason()),
                                result = network => result.map(drop),
                            }
                        })
                        .await;
                    active.complete(outcome);
                };
                // The application owns the sink until writes and final save have
                // settled, even if the network ends during a storage operation.
                let work = application(purpose, FileFlow::Member(active.clone()), records);
                let _ = tokio::join!(work, drive);
            }
            Err(ready) => {
                let _ = stream.finish_open(ready).await;
            }
        }
    }

    fn reserve(
        &self,
        key: &Key,
        actual: ChannelOrigin,
        request: &ChannelRequest,
        purpose: Purpose,
        body: BodyMode,
        transport: &T,
        budget: Arc<ChannelContext>,
    ) -> Result<Accept<T>, ChannelReady> {
        let mut channels = self.0.lock().unwrap();
        if let Some(attachment) = channels.get_mut(key) {
            if attachment.purpose != purpose || attachment.body != body {
                return Err(ChannelReady::Rejected);
            }
            let blocked = attachment.active.block_replacement.load(Ordering::Acquire);
            return attachment
                .replacements
                .reserve(
                    request,
                    blocked.then_some(ChannelReady::Connected { attached: false }),
                )
                .map(Accept::Replace)
                .map_err(ReplacementDenied::into_ready);
        }
        let (replacements, incoming) = ReplacementSlot::open(actual, request)?;
        if channels.len() >= 16 {
            return Err(ChannelReady::Busy);
        }
        let active = Active::new(transport.clone(), budget, request.id.clone(), purpose);
        channels.insert(
            key.clone(),
            Attachment {
                purpose,
                body,
                replacements,
                active: active.clone(),
            },
        );
        Ok(Accept::New(active, incoming))
    }
}

enum Accept<T> {
    Replace(mpsc::OwnedPermit<Incoming<T>>),
    New(Arc<Active<T>>, mpsc::Receiver<Incoming<T>>),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::business_channel;

    #[tokio::test]
    async fn prefix_progress_cannot_repeat_or_replace_ready() {
        use tokio::io::AsyncWriteExt;
        let size = 4_u64 << 30;
        for repeat in [true, false] {
            let (stream, _, mut peer) = DataStream::local(4096);
            let mut stream = FileStream::from_data(stream);
            let progress = serde_json::to_vec(&PrefixProgress {
                verified_prefix: size,
            })
            .unwrap();
            let ready = serde_json::to_vec(&super::super::Reply::Ready { offset: size }).unwrap();
            for bytes in [&progress, if repeat { &progress } else { &ready }] {
                peer.write_all(&(bytes.len() as u32).to_be_bytes())
                    .await
                    .unwrap();
                peer.write_all(bytes).await.unwrap();
            }
            let result = stream.read_preparation(size).await;
            if repeat {
                assert!(result.is_err());
            } else {
                assert!(
                    matches!(result, Ok(super::super::Reply::Ready { offset }) if offset == size)
                );
            }
        }
    }

    #[derive(Clone)]
    struct Stub;
    impl FileTransport for Stub {
        fn status(&self) -> serde_json::Value {
            serde_json::Value::Null
        }
        fn abort(&self, _: u32, _: &[u8]) {}
        fn peer_error(&self) -> Option<FileError> {
            None
        }
        async fn closed(&self) {
            std::future::pending().await
        }
    }
    impl ChannelTransport for Stub {}

    #[test]
    fn replacement_must_keep_the_original_body_mode() {
        let channels = FileChannels::<Stub>::default();
        let origin = ChannelOrigin {
            connection: [7; 32],
            stream: 1,
        };
        let mut request = ChannelRequest {
            origin: origin.clone(),
            id: "file".into(),
            resume: false,
            generation: 0,
        };
        let key = (iroh::SecretKey::generate().public(), request.id.clone());
        let budget = ChannelContext::new(Default::default()).unwrap();
        let Accept::New(_active, _incoming) = channels
            .reserve(
                &key,
                origin.clone(),
                &request,
                Purpose::Transfer,
                BodyMode::RawStream,
                &Stub,
                budget.clone(),
            )
            .ok()
            .unwrap()
        else {
            panic!("initial attachment");
        };
        request.resume = true;
        request.generation = 1;
        assert!(matches!(
            channels.reserve(
                &key,
                origin.clone(),
                &request,
                Purpose::Transfer,
                BodyMode::Framed,
                &Stub,
                budget.clone()
            ),
            Err(ChannelReady::Rejected)
        ));
        assert!(matches!(
            channels.reserve(
                &key,
                origin,
                &request,
                Purpose::Transfer,
                BodyMode::RawStream,
                &Stub,
                budget
            ),
            Ok(Accept::Replace(_))
        ));
    }

    #[test]
    fn open_wire_format_defaults_legacy_body_to_framed_and_roundtrips_raw_stream() {
        let req = ChannelRequest {
            origin: ChannelOrigin {
                connection: [7u8; 32],
                stream: 1,
            },
            id: "0123456789abcdef0123456789abcdef".into(),
            resume: false,
            generation: 0,
        };
        let raw_open = Open {
            request: req.clone(),
            purpose: Purpose::Transfer,
            body: BodyMode::RawStream,
        };
        let encoded = serde_json::to_vec(&raw_open).unwrap();
        let decoded: Open = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(decoded.body, BodyMode::RawStream);
        assert_eq!(decoded.purpose, Purpose::Transfer);

        let framed_open = Open {
            request: req,
            purpose: Purpose::Transfer,
            body: BodyMode::Framed,
        };
        let framed_json = serde_json::to_string(&framed_open).unwrap();
        assert!(!framed_json.contains("\"body\""));
        let legacy: Open = serde_json::from_str(&framed_json).unwrap();
        assert_eq!(legacy.body, BodyMode::Framed);
        assert_eq!(default_body_mode(Purpose::Transfer), BodyMode::RawStream);
        assert_eq!(default_body_mode(Purpose::CheckSender), BodyMode::Framed);
    }

    #[test]
    fn channel_idle_timeout_always_exceeds_recovery_window() {
        let mut policy = crate::forwarding::ChannelPolicy::default();
        policy.recovery_ms = 60_000;
        let budget = ChannelContext::new(policy).unwrap();
        assert!(channel_idle_timeout(&budget) > Duration::from_millis(60_000));

        let mut short = crate::forwarding::ChannelPolicy::default();
        short.recovery_ms = 1_500;
        let short_budget = ChannelContext::new(short).unwrap();
        assert_eq!(channel_idle_timeout(&short_budget), STREAM_IDLE);
    }

    #[tokio::test]
    async fn a_single_raw_delivery_can_be_drained_in_browser_storage_slices() {
        let budget = ChannelContext::new(Default::default()).unwrap();
        let channel = Arc::new(BusinessChannel::file_transfer(budget));
        let bytes: Vec<u8> = (0..FILE_BODY_CHUNK_BYTES)
            .map(|i| (i % 251) as u8)
            .collect();
        channel.test_push_received(Bytes::from(bytes.clone()), true);
        let (writer, reader) = BusinessChannel::direct_io(channel);
        let mut stream = FileStream::from_channel(writer, reader, BodyMode::RawStream, STREAM_IDLE);
        let mut saved = Vec::new();
        while saved.len() < bytes.len() {
            let chunk = stream.read_body_chunk(65536).await.unwrap();
            assert!(!chunk.is_empty() && chunk.len() <= 65536);
            saved.extend(chunk);
        }
        stream.read_body_end().await.unwrap();
        assert_eq!(saved, bytes);
    }

    #[tokio::test]
    async fn raw_stream_read_body_end_accepts_clean_eof_and_rejects_trailing_bytes() {
        let budget = ChannelContext::new(Default::default()).unwrap();

        // Case 1: clean EOF after exact payload -> read_body_end returns Ok(()).
        let clean = Arc::new(BusinessChannel::file_transfer(budget.clone()));
        clean.test_push_received(Bytes::from_static(b"hello raw"), true);
        let (writer, reader) = BusinessChannel::direct_io(clean);
        let mut stream = FileStream::from_channel(writer, reader, BodyMode::RawStream, STREAM_IDLE);
        assert_eq!(stream.body_mode(), BodyMode::RawStream);
        let chunk = stream.read_body_chunk(9).await.unwrap();
        assert_eq!(chunk, b"hello raw");
        stream.read_body_end().await.unwrap();

        // Case 2: 0-byte body with clean EOF -> read_body_end returns Ok(()).
        let empty = Arc::new(BusinessChannel::file_transfer(budget.clone()));
        empty.test_push_received(Bytes::new(), true);
        let (writer, reader) = BusinessChannel::direct_io(empty);
        let mut empty_stream =
            FileStream::from_channel(writer, reader, BodyMode::RawStream, STREAM_IDLE);
        empty_stream.read_body_end().await.unwrap();

        // Case 3: trailing garbage byte after exact payload -> InvalidData (mapped to InvalidFile).
        let trailing = Arc::new(BusinessChannel::file_transfer(budget));
        trailing.test_push_received(Bytes::from_static(b"hello raw!"), true);
        let (writer, reader) = BusinessChannel::direct_io(trailing);
        let mut bad_stream =
            FileStream::from_channel(writer, reader, BodyMode::RawStream, STREAM_IDLE);
        let chunk = bad_stream.read_body_chunk(9).await.unwrap();
        assert_eq!(chunk, b"hello raw");
        let err = bad_stream.read_body_end().await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn member_file_stops_do_not_alias_channel_or_legacy_codes() {
        for reason in [
            FileError::Cancelled,
            FileError::AccessRevoked,
            FileError::ServiceDisabled,
            FileError::Busy,
            FileError::Rejected,
        ] {
            let code = crate::file_transfer::stop_code(reason);
            let stop = u64::from(member_stop_code(code));
            let end = FlowEnd::PeerStop(stop);
            let ChannelError::Business(error) = business_channel::carrier_end(&Physical(Stub), end)
            else {
                panic!("file stop must end the transfer");
            };
            assert_eq!(failure(&error.into()), Some(End::Failed(reason)));
            assert_eq!(file_error(u64::from(code)), None);
            assert_eq!(file_error((1 << 40) + stop), None);
            let scoped = io::Error::other(FlowEnd::PeerStop(u64::from(code)));
            assert_eq!(crate::file_transfer::wire(scoped), reason);
        }
        let denied = OpenReceiptLost(io::Error::other(FlowEnd::AdmissionDenied));
        assert_eq!(
            failure(&denied.into()),
            Some(End::Failed(FileError::AccessRevoked))
        );
        let ended = OpenReceiptLost(io::Error::other(FlowEnd::PeerStop(u64::from(FILE_END))));
        assert_eq!(failure(&ended.into()), Some(End::Interrupted));
    }

    #[tokio::test]
    async fn carrier_loss_cannot_cancel_or_finish_a_raw_file() {
        for end in [
            FlowEnd::Lost,
            FlowEnd::Eof,
            FlowEnd::Superseded,
            FlowEnd::ClosedStream,
        ] {
            let io = io::Error::other(end.clone());
            assert_eq!(crate::file_transfer::wire(io), FileError::Interrupted);
            assert!(matches!(
                business_channel::carrier_end(&Physical(Stub), end),
                ChannelError::NetworkInterrupted
            ));
            let active = Active::new(
                Stub,
                ChannelContext::new(Default::default()).unwrap(),
                "dropped".into(),
                Purpose::Transfer,
            );
            let (writer, reader) = BusinessChannel::direct_io(active.channel.clone());
            let mut stream =
                FileStream::from_channel(writer, reader, BodyMode::RawStream, STREAM_IDLE);
            let outcome = active
                .channel
                .run_direct(async { Err(RecoveryExpired.into()) })
                .await;
            active.complete(outcome);
            let flow = FileFlow::Member(active);
            assert!(flow.finally_interrupted());
            assert_eq!(flow.peer_error(), None);
            let error = stream.read_body_end().await.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted);
        }
    }

    #[test]
    fn admission_close_revokes_without_pausing_while_recovery_and_file_end_interrupt() {
        let budget = ChannelContext::new(Default::default()).unwrap();

        let denied = Active::new(Stub, budget.clone(), "denied".into(), Purpose::Transfer);
        denied.complete(Err(io::Error::other(FlowEnd::AdmissionDenied).into()));
        let denied_flow = FileFlow::Member(denied);
        assert_eq!(denied_flow.peer_error(), Some(FileError::AccessRevoked));
        assert!(!denied_flow.finally_interrupted());

        let local_close = Active::new(Stub, budget.clone(), "local".into(), Purpose::Transfer);
        local_close.complete(Err(io::Error::other(FlowEnd::LocallyClosed).into()));
        let local_flow = FileFlow::Member(local_close);
        assert_eq!(local_flow.peer_error(), None);
        assert!(!local_flow.finally_interrupted());

        let expired = Active::new(Stub, budget.clone(), "expired".into(), Purpose::Transfer);
        expired.complete(Err(RecoveryExpired.into()));
        let expired_flow = FileFlow::Member(expired);
        assert_eq!(expired_flow.peer_error(), None);
        assert!(expired_flow.finally_interrupted());

        let file_end = Active::new(Stub, budget, "file-end".into(), Purpose::Transfer);
        let end_io = io::Error::other(FlowEnd::PeerStop(u64::from(FILE_END)));
        file_end.complete(Err(end_io.into()));
        let end_flow = FileFlow::Member(file_end);
        assert_eq!(end_flow.peer_error(), None);
        assert!(end_flow.finally_interrupted());
    }
}

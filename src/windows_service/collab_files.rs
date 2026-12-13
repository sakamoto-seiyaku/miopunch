//! Service/companion boundary for the dedicated Conn #4 file data plane.
//! Only the interactive companion opens user filesystem paths.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::File,
    future::Future,
    io::{self, Read, Seek, SeekFrom},
    path::{Component, Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{Context, Poll, ready},
    time::Duration,
};

use miocube_types::host_ipc::frame::BinaryPayload;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot},
    task::JoinSet,
};
use tokio_util::sync::{CancellationToken, PollSemaphore, PollSender};
use zeroize::Zeroizing;

use crate::{
    file_transfer::{FileError, FileFuture, FileOffer, FileSink},
    native_file_transfer::{
        CompanionShareTree, DragEntry, DragFile, ExternalFileTransferBackend, FileBackendCall,
        ReceiveBody, SendBody,
    },
};

use super::{
    collab_proto::{
        CAP_FILE_TRANSFER_V1, COLLAB_CHUNK_MAX_PAYLOAD, COLLAB_MAX_INFLIGHT_RPCS,
        COLLAB_REPLENISH_THRESHOLD, COLLAB_WINDOW_CHUNKS, CollabChunkHeader, FileChunkSubkind,
        FileDataControl, FileDataOfferEntry, FileDataStreamOpened,
    },
    ipc::{
        BinaryChannelKind, BinaryFrame, ControlMessage, FrameReader, IpcError, IpcFrame,
        MAX_HELLO_FRAME_BYTES, OwnedFrame, ValidatedPipeClient, write_frame_with_timeout,
    },
    leases::{ConnectionId, ConnectionLeaseGuard},
    user_protocol::FileReceiveFolderDto,
};

pub const ERR_NO_INTERACTIVE_COMPANION: &str = "NO_INTERACTIVE_COMPANION";

pub type FileDataReader = Box<dyn AsyncRead + Unpin + Send + 'static>;
pub type FileDataWriter = Box<dyn AsyncWrite + Unpin + Send + 'static>;
pub type FileStorageCall<'a, T> = Pin<Box<dyn Future<Output = io::Result<T>> + Send + 'a>>;

pub struct FileDataSendStream {
    pub stream_id: u64,
    pub total_bytes: u64,
    pub reader: FileDataReader,
}

pub struct FileDataReceiveStream {
    pub stream_id: u64,
    pub written_bytes: u64,
    pub writer: FileDataWriter,
}

const FRAME_TIMEOUT: Duration = Duration::from_secs(10);
const RPC_TIMEOUT: Duration = Duration::from_secs(20);
const OUTBOUND_CAPACITY: usize = 32;
const MAX_STREAMS: usize = 32;
const STREAM_CLOSED: &str = "companion file stream closed";
const PARTIAL_DIR: &str = ".miocube-partial";
// Optional Conn #4 Hello metadata; older peers can ignore the marker.
const TRIM_READ: &str = "file_trim_read_v1";
const LIVE_CHECKPOINT: &str = "file_live_checkpoint_v1";
const BATCH_RETURN: &str = "file_batch_return_v1";
const RECEIVE_FOLDER_CHOSEN: &str = "files-receive-folder-chosen";

#[derive(Clone, Default)]
struct ReceiveDirectoryState {
    path: Option<PathBuf>,
    chosen: bool,
}

impl ReceiveDirectoryState {
    fn folder(self) -> Option<(FileReceiveFolderDto, PathBuf)> {
        let path = self.path?;
        let mode = if self.chosen {
            FileReceiveFolderDto::ChosenDirectory { path: path.clone() }
        } else {
            FileReceiveFolderDto::SystemDownloads
        };
        Some((mode, path))
    }
}

fn protocol(message: impl Into<String>) -> IpcError {
    IpcError::ProtocolViolation(message.into())
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn stream_closed() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, STREAM_CLOSED)
}

fn companion_detached() -> io::Error {
    io::Error::new(
        io::ErrorKind::NotConnected,
        IpcError::NoInteractiveCompanion,
    )
}

fn incomplete() -> io::Error {
    io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "file stream ended before its declared length",
    )
}

fn warn_storage_error(operation: &'static str, error: &io::Error) {
    tracing::warn!(
        operation,
        error_kind = ?error.kind(),
        raw_os_error = ?error.raw_os_error(),
        "Conn #4 storage operation failed"
    );
}

fn wire_path(path: &Path) -> Result<String, IpcError> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| invalid("file data path must be valid Unicode").into())
}

fn control(request_id: Option<u64>, message: FileDataControl) -> IpcFrame {
    IpcFrame::Control(ControlMessage::FileDataMessage {
        request_id,
        message,
    })
}

fn chunk(
    stream_id: u64,
    offset: u64,
    subkind: FileChunkSubkind,
    payload: &[u8],
) -> Result<IpcFrame, IpcError> {
    Ok(IpcFrame::Binary(BinaryFrame {
        channel: BinaryChannelKind::FileChunk,
        payload: CollabChunkHeader {
            subkind: subkind as u8,
            stream_id,
            offset_or_seq: offset,
        }
        .encode(payload)?,
    }))
}

type Payload = BinaryPayload<Zeroizing<Vec<u8>>>;

enum Inbound {
    Data(Payload),
    Sync(u64, oneshot::Sender<io::Result<()>>),
}

struct Incoming {
    frames: mpsc::Sender<Inbound>,
    next: u64,
    end: u64,
    credits: u32,
}

struct Outgoing {
    credits: Arc<Semaphore>,
    ready_to_finish: AtomicBool,
    cancel: CancellationToken,
}

#[derive(Default)]
struct Routes {
    pending: HashMap<u64, oneshot::Sender<FileDataControl>>,
    incoming: HashMap<u64, Incoming>,
    outgoing: HashMap<u64, Arc<Outgoing>>,
}

struct FileLink {
    outbound: mpsc::Sender<IpcFrame>,
    cancel: CancellationToken,
    routes: Mutex<Routes>,
    trim_read: AtomicBool,
    live_checkpoint: AtomicBool,
    batch_return: AtomicBool,
    returns: Mutex<VecDeque<(String, u32, u64)>>,
    capacity: tokio::sync::Notify,
    abort_slots: Arc<Semaphore>,
    runtime: tokio::runtime::Handle,
}

impl FileLink {
    fn new(parent: &CancellationToken) -> (Arc<Self>, mpsc::Receiver<IpcFrame>) {
        let (outbound, frames) = mpsc::channel(OUTBOUND_CAPACITY);
        (
            Arc::new(Self {
                outbound,
                cancel: parent.child_token(),
                routes: Mutex::default(),
                trim_read: AtomicBool::new(false),
                live_checkpoint: AtomicBool::new(false),
                batch_return: AtomicBool::new(false),
                returns: Default::default(),
                capacity: Default::default(),
                abort_slots: Arc::new(Semaphore::new(MAX_STREAMS)),
                runtime: tokio::runtime::Handle::current(),
            }),
            frames,
        )
    }

    fn close(&self) {
        self.cancel.cancel();
        let routes = std::mem::take(&mut *self.routes.lock().unwrap());
        for route in routes.outgoing.values() {
            route.credits.close();
        }
    }

    async fn send(&self, frame: IpcFrame) -> Result<(), IpcError> {
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Err(IpcError::NoInteractiveCompanion),
            res = self.outbound.send(frame) => res.map_err(|_| IpcError::NoInteractiveCompanion),
        }
    }

    async fn call(&self, id: u64, message: FileDataControl) -> Result<FileDataControl, IpcError> {
        let (tx, rx) = oneshot::channel();
        {
            let mut routes = self.routes.lock().unwrap();
            if self.cancel.is_cancelled() {
                return Err(IpcError::NoInteractiveCompanion);
            }
            if routes.pending.len() >= COLLAB_MAX_INFLIGHT_RPCS {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "too many pending file data requests",
                )
                .into());
            }
            routes.pending.insert(id, tx);
        }
        struct Pending<'a>(&'a FileLink, u64);
        impl Drop for Pending<'_> {
            fn drop(&mut self) {
                self.0.routes.lock().unwrap().pending.remove(&self.1);
                self.0.capacity.notify_one();
            }
        }
        let _pending = Pending(self, id);
        let storage = storage_barrier(&message);
        let exchange = async {
            self.send(control(Some(id), message)).await?;
            tokio::select! {
                biased;
                _ = self.cancel.cancelled() => Err(IpcError::NoInteractiveCompanion),
                res = rx => res.map_err(|_| IpcError::NoInteractiveCompanion),
            }
        };
        let response = if storage {
            exchange.await?
        } else {
            tokio::time::timeout(RPC_TIMEOUT, exchange)
                .await
                .map_err(|_| IpcError::Timeout("file data request"))??
        };
        match response {
            FileDataControl::Error {
                request_id,
                code,
                message,
            } if request_id == id => {
                let kind = match code.as_str() {
                    "INVALID_INPUT" => io::ErrorKind::InvalidInput,
                    "PERMISSION_DENIED" => io::ErrorKind::PermissionDenied,
                    "NOT_FOUND" => io::ErrorKind::NotFound,
                    "INVALID_DATA" => io::ErrorKind::InvalidData,
                    _ => io::ErrorKind::Other,
                };
                Err(io::Error::new(kind, message).into())
            }
            FileDataControl::Error { .. } => Err(protocol("file data error request ID mismatch")),
            response => Ok(response),
        }
    }

    fn queue_return(self: &Arc<Self>, share: String, index: u32, id: u64) {
        let start = {
            let mut queue = self.returns.lock().unwrap();
            if queue.len() >= MAX_SHARE_RECORDS + COLLAB_MAX_INFLIGHT_RPCS {
                drop(queue);
                self.close();
                return;
            }
            queue.push_back((share, index, id));
            queue.len() == 1
        };
        if start {
            let link = self.clone();
            self.runtime.spawn(async move {
                link.return_sources().await;
            });
        }
    }

    async fn return_sources(&self) {
        let batch = self.batch_return.load(Ordering::Acquire);
        loop {
            let (id, count, message) = {
                let queue = self.returns.lock().unwrap();
                let (share, index, id) = queue.front().unwrap();
                if batch {
                    let indices: Vec<_> = queue
                        .iter()
                        .take(128)
                        .take_while(|(key, _, _)| key == share)
                        .map(|(_, index, _)| *index)
                        .collect();
                    (
                        *id,
                        indices.len(),
                        FileDataControl::ReleaseShareEntries {
                            share_id: share.clone(),
                            indices,
                        },
                    )
                } else {
                    (
                        *id,
                        1,
                        FileDataControl::ReleaseShareEntry {
                            share_id: share.clone(),
                            entry_index: *index,
                        },
                    )
                }
            };
            // Only this worker waits for admission. Retain the queue head until
            // acknowledged; a full RPC table must never lose a Drop return.
            loop {
                let available = self.capacity.notified();
                if self.routes.lock().unwrap().pending.len() >= COLLAB_MAX_INFLIGHT_RPCS {
                    tokio::select! {
                        _ = self.cancel.cancelled() => return,
                        _ = available => continue,
                    }
                }
                match self.call(id, message.clone()).await {
                    Ok(FileDataControl::ShareEntryReleased) => break,
                    Err(IpcError::Timeout(_)) if batch => continue,
                    Err(IpcError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {
                        continue;
                    }
                    _ => {
                        self.close();
                        return;
                    }
                }
            }
            let mut queue = self.returns.lock().unwrap();
            queue.drain(..count);
            if queue.is_empty() {
                return;
            }
        }
    }

    fn incoming(
        &self,
        id: u64,
        offset: u64,
        end: u64,
    ) -> Result<mpsc::Receiver<Inbound>, IpcError> {
        // A single ordered barrier is not a data credit.
        let (frames, rx) = mpsc::channel(COLLAB_WINDOW_CHUNKS as usize + 1);
        let mut routes = self.routes.lock().unwrap();
        self.check_new_stream(&routes, id)?;
        routes.incoming.insert(
            id,
            Incoming {
                frames,
                next: offset,
                end,
                credits: 0,
            },
        );
        Ok(rx)
    }

    fn outgoing(&self, id: u64) -> Result<Arc<Outgoing>, IpcError> {
        let mut routes = self.routes.lock().unwrap();
        self.check_new_stream(&routes, id)?;
        let route = Arc::new(Outgoing {
            credits: Arc::new(Semaphore::new(0)),
            ready_to_finish: AtomicBool::new(false),
            cancel: self.cancel.child_token(),
        });
        routes.outgoing.insert(id, route.clone());
        Ok(route)
    }

    fn check_new_stream(&self, routes: &Routes, id: u64) -> Result<(), IpcError> {
        if self.cancel.is_cancelled() {
            return Err(IpcError::NoInteractiveCompanion);
        }
        if id == 0 || routes.incoming.contains_key(&id) || routes.outgoing.contains_key(&id) {
            return Err(protocol("invalid or duplicate file stream ID"));
        }
        if routes.incoming.len() + routes.outgoing.len() >= MAX_STREAMS {
            return Err(io::Error::other("too many active file streams").into());
        }
        Ok(())
    }

    fn remove_stream(&self, id: u64) {
        let mut routes = self.routes.lock().unwrap();
        routes.incoming.remove(&id);
        if let Some(route) = routes.outgoing.remove(&id) {
            route.cancel.cancel();
            route.credits.close();
        }
    }

    fn abort_stream(self: &Arc<Self>, id: u64, reason: String) {
        self.remove_stream(id);
        if self.cancel.is_cancelled() {
            return;
        }
        let frame = control(
            None,
            FileDataControl::AbortStream {
                stream_id: id,
                reason,
            },
        );
        if let Err(mpsc::error::TrySendError::Full(frame)) = self.outbound.try_send(frame) {
            // Drop cannot wait for the pipe. Bound deferred aborts separately
            // so that a full data queue need not revoke unrelated streams.
            if let Ok(permit) = self.abort_slots.clone().try_acquire_owned() {
                let link = self.clone();
                self.runtime.spawn(async move {
                    let _permit = permit;
                    if tokio::time::timeout(FRAME_TIMEOUT, link.send(frame))
                        .await
                        .is_err()
                    {
                        link.close();
                    }
                });
            } else {
                self.close();
            }
        }
    }

    fn grant(&self, id: u64, chunks: u32) -> Option<IpcFrame> {
        let mut routes = self.routes.lock().unwrap();
        let route = routes.incoming.get_mut(&id)?;
        if route.next == route.end {
            return None;
        }
        debug_assert!(route.credits + chunks <= COLLAB_WINDOW_CHUNKS);
        route.credits += chunks;
        Some(control(
            None,
            FileDataControl::Credit {
                stream_id: id,
                chunks,
            },
        ))
    }

    fn accept_credit(&self, id: u64, chunks: u32) -> Result<(), IpcError> {
        let routes = self.routes.lock().unwrap();
        if chunks == 0 || chunks > COLLAB_WINDOW_CHUNKS {
            return Err(protocol("invalid file stream credit grant"));
        }
        if let Some(route) = routes.outgoing.get(&id) {
            if route.credits.available_permits() + chunks as usize > COLLAB_WINDOW_CHUNKS as usize {
                return Err(protocol("file stream exceeded its credit window"));
            }
            route.credits.add_permits(chunks as usize);
        }
        Ok(())
    }

    fn accept_chunk(&self, frame: Payload, subkind: FileChunkSubkind) -> Result<(), IpcError> {
        let (header, frame) = CollabChunkHeader::decode_owned(frame)?;
        let bytes = frame.payload();
        if frame.channel != BinaryChannelKind::FileChunk || header.subkind != subkind as u8 {
            return Err(protocol(
                "unexpected binary channel or file chunk direction",
            ));
        }
        let mut routes = self.routes.lock().unwrap();
        let Some(route) = routes.incoming.get_mut(&header.stream_id) else {
            // Chunks already on the pipe can race a locally cancelled stream.
            return Ok(());
        };
        let end = route.next.checked_add(bytes.len() as u64);
        if bytes.is_empty()
            || route.credits == 0
            || header.offset_or_seq != route.next
            || end.is_none_or(|end| end > route.end)
        {
            return Err(protocol("file chunk outside stream range or credit window"));
        }
        route.next += bytes.len() as u64;
        route.credits -= 1;
        match route.frames.try_send(Inbound::Data(frame)) {
            Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                Err(protocol("file stream ingress overflow"))
            }
        }
    }
}

struct LinkLifetime(Arc<FileLink>);

impl Drop for LinkLifetime {
    fn drop(&mut self) {
        self.0.close();
    }
}

struct StreamLifetime {
    link: Arc<FileLink>,
    id: u64,
    abort: bool,
}

impl StreamLifetime {
    fn new(link: Arc<FileLink>, id: u64) -> Self {
        Self {
            link,
            id,
            abort: true,
        }
    }
}

impl Drop for StreamLifetime {
    fn drop(&mut self) {
        if self.abort {
            self.link
                .abort_stream(self.id, "file stream cancelled".into());
        }
    }
}

type Request = (Option<u64>, FileDataControl);

async fn read_frames<R: AsyncRead + Unpin>(
    mut io: R,
    mut reader: FrameReader,
    link: &FileLink,
    requests: Option<&mpsc::Sender<Request>>,
) -> Result<(), IpcError> {
    let incoming = if requests.is_some() {
        FileChunkSubkind::ReceiveWrite
    } else {
        FileChunkSubkind::SendRead
    };
    loop {
        let message = match reader.read_owned_frame(&mut io).await? {
            OwnedFrame::Binary(frame) => {
                link.accept_chunk(frame, incoming)?;
                continue;
            }
            OwnedFrame::Control(message) => message,
        };
        match message {
            ControlMessage::Shutdown { .. } => return Ok(()),
            ControlMessage::FileDataMessage {
                request_id,
                message,
            } => match (request_id, message) {
                (None, FileDataControl::Credit { stream_id, chunks }) => {
                    link.accept_credit(stream_id, chunks)?;
                }
                (None, FileDataControl::AbortStream { stream_id, .. }) if requests.is_none() => {
                    link.remove_stream(stream_id);
                }
                (None, message @ FileDataControl::AbortStream { .. }) => {
                    requests
                        .unwrap()
                        .try_send((None, message))
                        .map_err(|_| protocol("companion file data command queue unavailable"))?;
                }
                (Some(id), message) if id != 0 => {
                    if let Some(requests) = requests {
                        requests.try_send((Some(id), message)).map_err(|_| {
                            protocol("companion file data command queue unavailable")
                        })?;
                    } else if let Some(tx) = link.routes.lock().unwrap().pending.remove(&id) {
                        let _ = tx.send(message);
                    }
                }
                _ => return Err(protocol("unexpected unsolicited file data control")),
            },
            _ => return Err(protocol("unexpected frame on Conn #4")),
        }
    }
}

async fn write_frames<W: AsyncWrite + Unpin>(
    mut io: W,
    mut frames: mpsc::Receiver<IpcFrame>,
) -> Result<(), IpcError> {
    while let Some(frame) = frames.recv().await {
        write_frame_with_timeout(&mut io, &frame, FRAME_TIMEOUT).await?;
    }
    Ok(())
}

async fn pump<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    reader: FrameReader,
    link: &FileLink,
    frames: mpsc::Receiver<IpcFrame>,
    requests: Option<&mpsc::Sender<Request>>,
) -> Result<(), IpcError> {
    let (read, write) = tokio::io::split(stream);
    tokio::select! {
        biased;
        _ = link.cancel.cancelled() => Ok(()),
        result = read_frames(read, reader, link, requests) => result,
        result = write_frames(write, frames) => result,
    }
}

struct RemoteReader {
    life: StreamLifetime,
    frames: mpsc::Receiver<Inbound>,
    outbound: PollSender<IpcFrame>,
    chunk: Option<(Payload, usize)>,
    remaining: u64,
    consumed: u32,
}

impl AsyncRead for RemoteReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.remaining == 0 || buffer.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        if this.life.link.cancel.is_cancelled() {
            return Poll::Ready(Err(companion_detached()));
        }
        if this.consumed == COLLAB_REPLENISH_THRESHOLD {
            ready!(this.outbound.poll_reserve(cx)).map_err(|_| stream_closed())?;
            if let Some(frame) = this.life.link.grant(this.life.id, this.consumed) {
                this.outbound
                    .send_item(frame)
                    .map_err(|_| stream_closed())?;
            } else {
                this.outbound.abort_send();
            }
            this.consumed = 0;
        }
        if this.chunk.is_none() {
            let Inbound::Data(chunk) = ready!(this.frames.poll_recv(cx)).ok_or_else(incomplete)?
            else {
                return Poll::Ready(Err(invalid("unexpected receive barrier")));
            };
            this.chunk = Some((chunk, 0));
        }
        let (chunk, at) = this.chunk.as_mut().unwrap();
        let chunk = chunk.payload();
        let count = buffer.remaining().min(chunk.len() - *at);
        buffer.put_slice(&chunk[*at..*at + count]);
        *at += count;
        this.remaining -= count as u64;
        if *at == chunk.len() {
            this.chunk = None;
            this.consumed += 1;
        }
        if this.remaining == 0 {
            this.life.link.remove_stream(this.life.id);
            this.life.abort = false;
        }
        Poll::Ready(Ok(()))
    }
}

struct RemoteWriter {
    life: StreamLifetime,
    route: Arc<Outgoing>,
    credits: PollSemaphore,
    outbound: PollSender<IpcFrame>,
    permit: Option<OwnedSemaphorePermit>,
    offset: u64,
    end: u64,
    closed: bool,
}

impl AsyncWrite for RemoteWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.life.link.cancel.is_cancelled() {
            return Poll::Ready(Err(companion_detached()));
        }
        if this.closed || this.route.credits.is_closed() {
            return Poll::Ready(Err(stream_closed()));
        }
        if buffer.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let count = (this.end - this.offset)
            .min(COLLAB_CHUNK_MAX_PAYLOAD as u64)
            .min(buffer.len() as u64) as usize;
        if count == 0 {
            return Poll::Ready(Err(invalid("file write exceeds declared length")));
        }
        if this.permit.is_none() {
            this.permit = Some(ready!(this.credits.poll_acquire(cx)).ok_or_else(stream_closed)?);
        }
        ready!(this.outbound.poll_reserve(cx)).map_err(|_| stream_closed())?;
        let frame = chunk(
            this.life.id,
            this.offset,
            FileChunkSubkind::ReceiveWrite,
            &buffer[..count],
        )
        .map_err(io::Error::other)?;
        this.permit.take().unwrap().forget();
        this.outbound
            .send_item(frame)
            .map_err(|_| stream_closed())?;
        this.offset += count as u64;
        Poll::Ready(Ok(count))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.life.link.cancel.is_cancelled() {
            return Poll::Ready(Err(companion_detached()));
        }
        if self.route.credits.is_closed() {
            return Poll::Ready(Err(stream_closed()));
        }
        // All successful writes are enqueued in the same FIFO as FinishStream.
        // The finish RPC, not flush, is the companion's durable receipt.
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.closed {
            return Poll::Ready(Ok(()));
        }
        if this.life.link.cancel.is_cancelled() {
            return Poll::Ready(Err(companion_detached()));
        }
        if this.route.credits.is_closed() {
            return Poll::Ready(Err(stream_closed()));
        }
        this.permit = None;
        if this.offset == this.end {
            this.outbound.abort_send();
            this.route.ready_to_finish.store(true, Ordering::Release);
        } else {
            // Queue in order behind the accepted chunks and ahead of an
            // immediately following resume RPC.
            ready!(this.outbound.poll_reserve(cx)).map_err(|_| stream_closed())?;
            this.outbound
                .send_item(control(
                    None,
                    FileDataControl::AbortStream {
                        stream_id: this.life.id,
                        reason: "receive writer closed before completion".into(),
                    },
                ))
                .map_err(|_| stream_closed())?;
            this.life.link.remove_stream(this.life.id);
        }
        this.closed = true;
        this.life.abort = false;
        Poll::Ready(Ok(()))
    }
}

struct Attachment {
    id: ConnectionId,
    _client: ValidatedPipeClient,
    _capabilities: Vec<String>,
    receive_dir: Mutex<ReceiveDirectoryState>,
    directory_edit: tokio::sync::Mutex<()>,
    link: Option<Arc<FileLink>>,
}

/// Session 0 owner of the file data attachment, separate from the Conn #3 hub.
#[derive(Default)]
pub struct ServiceFileDataHub {
    client: Mutex<std::sync::Weak<crate::native_client::NativeClient>>,
    attachment: Mutex<Option<Arc<Attachment>>>,
    // Stream IDs cannot collide across attachments: finish takes only a stream ID.
    next_id: AtomicU64,
}

impl ServiceFileDataHub {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn into_native_file_transfer_backend(
        self: &Arc<Self>,
    ) -> Arc<dyn crate::native_file_transfer::ExternalFileTransferBackend> {
        Arc::new(NativeFileDataBackend(self.clone()))
    }

    pub(crate) fn set_node_client(&self, client: &Arc<crate::native_client::NativeClient>) {
        *self.client.lock().unwrap() = Arc::downgrade(client);
        if self.link().is_ok() {
            let files = client.runtime().files.clone();
            tokio::spawn(async move { files.reconcile_companion_storage().await });
        }
    }

    fn notify_service_sync(&self, invalidate_receiver: bool) {
        if let Some(client) = self.client.lock().unwrap().upgrade() {
            if invalidate_receiver {
                client.runtime().policy.invalidate_file_receiver();
            }
            client.notify_service_sync();
        }
    }

    async fn retry_pending_cleanup(&self) {
        let files = self
            .client
            .lock()
            .unwrap()
            .upgrade()
            .map(|client| client.runtime().files.clone());
        if let Some(files) = files {
            files.reconcile_companion_storage().await;
        }
    }

    fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Registers authenticated Conn #4 metadata. Only serve_connection can bind its transport.
    pub fn attach(
        &self,
        connection_id: ConnectionId,
        client: ValidatedPipeClient,
        capabilities: Vec<String>,
        receive_dir: Option<PathBuf>,
    ) -> Result<(), IpcError> {
        self.install(connection_id, client, capabilities, receive_dir, None)
    }

    fn install(
        &self,
        id: ConnectionId,
        client: ValidatedPipeClient,
        capabilities: Vec<String>,
        receive_dir: Option<PathBuf>,
        link: Option<Arc<FileLink>>,
    ) -> Result<(), IpcError> {
        let mut active = self.attachment.lock().unwrap();
        if active.as_ref().is_some_and(|active| active.id >= id) {
            return Err(protocol("stale file data attachment"));
        }
        let chosen = capabilities.iter().any(|cap| cap == RECEIVE_FOLDER_CHOSEN);
        let has_link = link.is_some();
        let old = active.replace(Arc::new(Attachment {
            id,
            _client: client,
            _capabilities: capabilities,
            receive_dir: Mutex::new(ReceiveDirectoryState {
                path: receive_dir,
                chosen,
            }),
            directory_edit: Default::default(),
            link,
        }));
        let old_link = old.as_ref().and_then(|attachment| attachment.link.as_ref());
        if let Some(link) = old_link {
            link.close();
        }
        drop(active);
        if has_link || old_link.is_some() {
            self.notify_service_sync(true);
        }
        Ok(())
    }

    /// A stale connection ID must never detach a newer attachment.
    pub fn detach(&self, connection_id: ConnectionId) -> bool {
        let mut active = self.attachment.lock().unwrap();
        if active
            .as_ref()
            .is_none_or(|active| active.id != connection_id)
        {
            return false;
        }
        let link = active.take().and_then(|attachment| attachment.link.clone());
        if let Some(link) = &link {
            link.close();
        }
        drop(active);
        if link.is_some() {
            self.notify_service_sync(true);
        }
        true
    }

    fn current(&self) -> Result<Arc<Attachment>, IpcError> {
        self.attachment
            .lock()
            .unwrap()
            .as_ref()
            .filter(|active| {
                active
                    .link
                    .as_ref()
                    .is_none_or(|link| !link.cancel.is_cancelled())
            })
            .cloned()
            .ok_or(IpcError::NoInteractiveCompanion)
    }

    fn link(&self) -> Result<Arc<FileLink>, IpcError> {
        self.current()?
            .link
            .clone()
            .ok_or(IpcError::NoInteractiveCompanion)
    }

    pub fn is_attached(&self) -> bool {
        self.current().is_ok()
    }

    pub fn receive_dir(&self) -> Result<Option<PathBuf>, IpcError> {
        Ok(self.current()?.receive_dir.lock().unwrap().path.clone())
    }

    pub(crate) fn receive_folder(
        &self,
    ) -> Result<Option<(FileReceiveFolderDto, PathBuf)>, IpcError> {
        Ok(self.current()?.receive_dir.lock().unwrap().clone().folder())
    }

    pub async fn set_receive_dir(
        &self,
        path: Option<PathBuf>,
    ) -> Result<Option<PathBuf>, IpcError> {
        self.update_receive_dir(path, false).await
    }

    async fn update_receive_dir(
        &self,
        path: Option<PathBuf>,
        enabling: bool,
    ) -> Result<Option<PathBuf>, IpcError> {
        let active = self.current()?;
        // Keep companion edits and their metadata replies in the same order.
        let _edit = active.directory_edit.lock().await;
        let link = active
            .link
            .as_ref()
            .ok_or(IpcError::NoInteractiveCompanion)?;
        let chosen = path.is_some();
        let path = path.as_deref().map(wire_path).transpose()?;
        match link
            .call(self.next_id(), FileDataControl::SetReceiveDir { path })
            .await?
        {
            FileDataControl::ReceiveDirSet { path } => {
                let path = path.map(PathBuf::from);
                {
                    let current = self.attachment.lock().unwrap();
                    if !current
                        .as_ref()
                        .is_some_and(|now| Arc::ptr_eq(now, &active))
                        || link.cancel.is_cancelled()
                    {
                        return Err(IpcError::NoInteractiveCompanion);
                    }
                    *active.receive_dir.lock().unwrap() = ReceiveDirectoryState {
                        path: path.clone(),
                        chosen,
                    };
                }
                // A separate folder edit supersedes an in-flight enable. Its
                // own SetReceiveDir reply belongs to that enable, however.
                self.notify_service_sync(!enabling);
                Ok(path)
            }
            _ => Err(protocol("expected a receive-directory response")),
        }
    }

    /// Returns the task ID assigned to this share submission.
    pub async fn submit_share(&self, peer: &str, paths: Vec<PathBuf>) -> Result<String, IpcError> {
        let link = self.link()?;
        let request = FileDataControl::SubmitShare {
            peer: peer.into(),
            paths: paths
                .iter()
                .map(|path| wire_path(path))
                .collect::<Result<_, _>>()?,
        };
        match link.call(self.next_id(), request).await? {
            FileDataControl::ShareSubmitted { task_id } => Ok(task_id),
            _ => Err(protocol("expected a file share submission response")),
        }
    }

    pub async fn offer_inbound(
        &self,
        task_id: &str,
        peer: &str,
        files: Vec<FileDataOfferEntry>,
        total_bytes: u64,
    ) -> Result<bool, IpcError> {
        let link = self.link()?;
        let request = FileDataControl::OfferInbound {
            task_id: task_id.into(),
            peer: peer.into(),
            files,
            total_bytes,
        };
        match link.call(self.next_id(), request).await? {
            FileDataControl::OfferDecision {
                task_id: id,
                accepted,
                error,
            } if id == task_id => {
                if let Some(error) = error {
                    return Err(io::Error::other(error).into());
                }
                Ok(accepted)
            }
            _ => Err(protocol("expected a matching inbound offer decision")),
        }
    }

    /// Returns the full source length and a reader positioned at the offset.
    pub async fn open_send_stream(
        &self,
        task_id: &str,
        entry_index: u32,
        path: &Path,
        offset: u64,
    ) -> Result<FileDataSendStream, IpcError> {
        let path = wire_path(path)?;
        self.open_read(offset, |stream_id| FileDataControl::OpenSendStream {
            stream_id,
            task_id: task_id.into(),
            entry_index,
            path,
            offset,
        })
        .await
    }

    pub(crate) async fn open_tree_send_stream(
        &self,
        share_id: &str,
        entry: u32,
        tree_entry: u64,
        path: &Path,
        offset: u64,
    ) -> Result<FileDataSendStream, IpcError> {
        let path = wire_path(path)?;
        self.open_read(offset, |stream_id| FileDataControl::OpenTreeSendStream {
            stream_id,
            share_id: share_id.to_owned(),
            entry_index: entry,
            tree_entry,
            path,
            offset,
        })
        .await
    }

    pub(crate) fn release_share_entry(&self, share_id: String, entry_index: u32) {
        if let Ok(link) = self.link() {
            link.queue_return(share_id, entry_index, self.next_id());
        }
    }

    pub(crate) async fn describe_share_entry(
        &self,
        share_id: &str,
        entry: u32,
        path: &Path,
    ) -> Result<(DragFile, Vec<DragEntry>), IpcError> {
        use crate::file_transfer::{MAX_TREE_ENTRIES, TreeKind};
        let link = self.link()?;
        let path_text = wire_path(path)?;
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| valid_component(name))
            .ok_or_else(|| invalid("invalid share entry name"))?;
        let mut manifest = Vec::new();
        let mut description = None;
        loop {
            let reply = link
                .call(
                    self.next_id(),
                    FileDataControl::DescribeShareEntry {
                        share_id: share_id.to_owned(),
                        entry_index: entry,
                        path: path_text.clone(),
                        start: manifest.len() as u64,
                    },
                )
                .await?;
            let FileDataControl::ShareEntryDescription {
                size,
                tree_entries,
                entries,
            } = reply
            else {
                return Err(protocol("expected a share entry description"));
            };
            let count = tree_entries.unwrap_or(0);
            if count > MAX_TREE_ENTRIES
                || description.is_some_and(|previous| previous != (size, tree_entries))
                || manifest.len() as u64 + entries.len() as u64 > count
                || (entries.is_empty() && (manifest.len() as u64) < count)
            {
                return Err(protocol("inconsistent share manifest page"));
            }
            description = Some((size, tree_entries));
            for item in entries {
                let parent =
                    usize::try_from(item.parent).map_err(|_| invalid("invalid share parent"))?;
                if item.id != manifest.len() as u64 + 1
                    || parent >= item.id as usize
                    || !valid_component(&item.name)
                {
                    return Err(protocol("invalid share manifest entry"));
                }
                manifest.push(DragEntry {
                    parent,
                    name: item.name,
                    size: match item.kind {
                        TreeKind::Directory => None,
                        TreeKind::File { size, .. } => Some(size),
                    },
                });
            }
            if manifest.len() as u64 == count {
                return Ok((
                    DragFile {
                        id: crate::native_file_transfer::NativeFiles::new_task_id(),
                        name: name.to_owned(),
                        size,
                        tree_entries,
                        preview: None,
                    },
                    manifest,
                ));
            }
        }
    }

    async fn open_read(
        &self,
        offset: u64,
        request: impl FnOnce(u64) -> FileDataControl,
    ) -> Result<FileDataSendStream, IpcError> {
        let link = self.link()?;
        let stream_id = self.next_id();
        let mut life = StreamLifetime::new(link.clone(), stream_id);
        let request = request(stream_id);
        let total_bytes = match link.call(self.next_id(), request).await? {
            FileDataControl::StreamOpened {
                stream_id: id,
                progress: FileDataStreamOpened::Send { total_bytes },
            } if id == stream_id && total_bytes >= offset => total_bytes,
            _ => return Err(protocol("expected matching send stream length")),
        };
        let frames = link.incoming(stream_id, offset, total_bytes)?;
        if let Some(frame) = link.grant(stream_id, COLLAB_WINDOW_CHUNKS) {
            link.send(frame).await?;
        } else {
            link.remove_stream(stream_id);
            life.abort = false;
        }
        Ok(FileDataSendStream {
            stream_id,
            total_bytes,
            reader: Box::new(RemoteReader {
                life,
                frames,
                outbound: PollSender::new(link.outbound.clone()),
                chunk: None,
                remaining: total_bytes - offset,
                consumed: 0,
            }),
        })
    }

    async fn bind_receive_directory(
        &self,
        task: &str,
        directory: &Path,
        tree: Option<bool>,
    ) -> Result<(), IpcError> {
        let request = FileDataControl::BindReceiveDirectory {
            task_id: task.to_owned(),
            directory: wire_path(directory)?,
            tree,
        };
        match self.link()?.call(self.next_id(), request).await? {
            FileDataControl::ReceiveDirectoryBound => Ok(()),
            _ => Err(protocol("expected a bound receive directory")),
        }
    }

    async fn make_tree_directory(&self, task: &str, relative: &Path) -> Result<(), IpcError> {
        let request = FileDataControl::MakeTreeDirectory {
            task_id: task.to_owned(),
            relative_path: wire_path(relative)?,
        };
        match self.link()?.call(self.next_id(), request).await? {
            FileDataControl::TreeEntryReady => Ok(()),
            _ => Err(protocol("expected a staged tree directory")),
        }
    }

    async fn verify_tree_file(
        &self,
        task: &str,
        relative: &Path,
        size: u64,
        hash: blake3::Hash,
    ) -> Result<(), IpcError> {
        let request = FileDataControl::VerifyTreeFile {
            task_id: task.to_owned(),
            relative_path: wire_path(relative)?,
            size,
            blake3_hex: hash.to_hex().to_string(),
        };
        match self.link()?.call(self.next_id(), request).await? {
            FileDataControl::TreeEntryReady => Ok(()),
            _ => Err(protocol("expected a verified tree file")),
        }
    }

    async fn publish_tree(&self, task: &str, name: &str) -> Result<PathBuf, IpcError> {
        let request = FileDataControl::PublishTree {
            task_id: task.to_owned(),
            name: name.to_owned(),
        };
        match self.link()?.call(self.next_id(), request).await? {
            FileDataControl::TreePublished { saved_path } => Ok(saved_path.into()),
            _ => Err(protocol("expected a published tree path")),
        }
    }

    async fn checkpoint_receive(
        &self,
        stream_id: Option<u64>,
        task: &str,
        relative: &Path,
        offset: u64,
    ) -> Result<(), IpcError> {
        let link = self.link()?;
        if let Some(id) = stream_id {
            link.remove_stream(id);
        }
        let request = FileDataControl::CheckpointReceive {
            stream_id,
            task_id: task.to_owned(),
            relative_path: wire_path(relative)?,
            offset,
        };
        match link.call(self.next_id(), request).await? {
            FileDataControl::ReceiveCheckpointed => Ok(()),
            _ => Err(protocol("expected a durable receive checkpoint")),
        }
    }

    async fn read_partial(
        &self,
        task: &str,
        relative: &Path,
        bytes: u64,
    ) -> Result<FileDataReader, IpcError> {
        let relative_path = wire_path(relative)?;
        let stream = self
            .open_read(0, |stream_id| FileDataControl::OpenPartialRead {
                stream_id,
                task_id: task.to_owned(),
                relative_path,
                prefix_bytes: bytes,
            })
            .await?;
        if stream.total_bytes != bytes {
            return Err(protocol("partial read length does not match checkpoint"));
        }
        Ok(stream.reader)
    }

    async fn trim_partial(
        &self,
        task: &str,
        path: &Path,
        bytes: u64,
        hash: blake3::Hash,
    ) -> Result<(), IpcError> {
        let request = FileDataControl::TrimPartial {
            task_id: task.to_owned(),
            relative_path: wire_path(path)?,
            bytes,
            blake3_hex: hash.to_hex().to_string(),
        };
        match self.link()?.call(self.next_id(), request).await? {
            FileDataControl::ReceiveCheckpointed => Ok(()),
            _ => Err(protocol("expected a trimmed receive partial")),
        }
    }

    async fn recover_legacy(
        &self,
        task: &str,
        record: serde_json::Value,
        entries: &[serde_json::Value],
    ) -> Result<bool, IpcError> {
        let link = self.link()?;
        let mut record = Some(record);
        let mut pages = entries.chunks(128).peekable();
        loop {
            let page = pages.next().unwrap_or(&[]);
            let last = pages.peek().is_none();
            let request = FileDataControl::RecoverLegacyPage {
                task_id: task.to_owned(),
                record: record.take(),
                entries: page.to_vec(),
                last,
            };
            match link.call(self.next_id(), request).await? {
                FileDataControl::LegacyRecoveryProgress {
                    recovered: Some(recovered),
                } if last => return Ok(recovered),
                FileDataControl::LegacyRecoveryProgress { recovered: None } if !last => (),
                _ => return Err(protocol("unexpected legacy recovery response")),
            }
        }
    }

    async fn lookup_published(&self, offer: &FileOffer) -> Result<Option<PathBuf>, IpcError> {
        let request = FileDataControl::LookupPublished {
            task_id: offer.id.clone(),
            name: offer.name.clone(),
            size: offer.size,
            tree: offer.tree_entries.is_some(),
        };
        match self.link()?.call(self.next_id(), request).await? {
            FileDataControl::PublishedPath { path } => Ok(path.map(PathBuf::from)),
            _ => Err(protocol("expected a publication lookup response")),
        }
    }

    /// Session 0 receives only an append capability, never a user path to open.
    #[cfg(any(windows, test))]
    pub(crate) async fn stage_saved_into(
        &self,
        receipt: &crate::file_transfer::FileReceipt,
        path: &Path,
        dest: impl AsyncWrite + Unpin + Send,
        cancel: CancellationToken,
    ) -> Result<(), IpcError> {
        self.copy_saved(receipt, path, async move { Ok(dest) }, cancel)
            .await
    }

    #[cfg(any(windows, test))]
    pub(crate) async fn stage_saved_file(
        &self,
        receipt: &crate::file_transfer::FileReceipt,
        path: &Path,
        dest: &Path,
        cancel: CancellationToken,
    ) -> Result<(), IpcError> {
        let open = async {
            tokio::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(dest)
                .await
        };
        self.copy_saved(receipt, path, open, cancel).await
    }

    #[cfg(any(windows, test))]
    async fn copy_saved<W: AsyncWrite + Unpin + Send>(
        &self,
        receipt: &crate::file_transfer::FileReceipt,
        path: &Path,
        open: impl Future<Output = io::Result<W>> + Send,
        cancel: CancellationToken,
    ) -> Result<(), IpcError> {
        use sha2::{Digest, Sha256};
        let path = wire_path(path)?;
        let stage = async {
            let stream = self
                .open_read(0, |stream_id| FileDataControl::OpenSavedRead {
                    stream_id,
                    task_id: receipt.id.clone(),
                    path,
                    receipt: receipt.clone(),
                })
                .await?;
            if stream.total_bytes != receipt.size {
                return Err(integrity("saved file length changed").into());
            }
            let mut reader = stream.reader;
            let mut dest = open.await?;
            let mut remaining = receipt.size;
            let mut digest = Sha256::new();
            let mut buffer = Zeroizing::new(vec![0; COLLAB_CHUNK_MAX_PAYLOAD]);
            while remaining != 0 {
                let count = remaining.min(buffer.len() as u64) as usize;
                reader.read_exact(&mut buffer[..count]).await?;
                digest.update(&buffer[..count]);
                dest.write_all(&buffer[..count]).await?;
                remaining -= count as u64;
            }
            if hex::encode(digest.finalize()) != receipt.sha256 {
                return Err(integrity("saved file SHA-256 changed").into());
            }
            dest.flush().await?;
            Ok(())
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(io::Error::from(io::ErrorKind::Interrupted).into()),
            result = stage => result,
        }
    }

    /// Returns the durable resume position and a writer for the companion's partial file.
    pub async fn open_receive_stream(
        &self,
        task_id: &str,
        relative_path: &Path,
        expected_bytes: u64,
        offset: u64,
    ) -> Result<FileDataReceiveStream, IpcError> {
        let link = self.link()?;
        let relative_path = wire_path(relative_path)?;
        let stream_id = self.next_id();
        let route = link.outgoing(stream_id)?;
        let life = StreamLifetime::new(link.clone(), stream_id);
        let request = FileDataControl::OpenReceiveStream {
            stream_id,
            task_id: task_id.into(),
            relative_path,
            expected_bytes,
            offset,
        };
        let written_bytes = match link.call(self.next_id(), request).await? {
            FileDataControl::StreamOpened {
                stream_id: id,
                progress: FileDataStreamOpened::Receive { written_bytes },
            } if id == stream_id && written_bytes == offset && offset <= expected_bytes => {
                written_bytes
            }
            _ => return Err(protocol("expected matching receive stream offset")),
        };
        Ok(FileDataReceiveStream {
            stream_id,
            written_bytes,
            writer: Box::new(RemoteWriter {
                life,
                credits: PollSemaphore::new(route.credits.clone()),
                route,
                outbound: PollSender::new(link.outbound.clone()),
                permit: None,
                offset,
                end: expected_bytes,
                closed: false,
            }),
        })
    }

    /// Completes a closed writer and returns the companion's final saved path.
    pub async fn finish_receive_stream(
        &self,
        stream_id: u64,
        blake3_hex: Option<&str>,
    ) -> Result<PathBuf, IpcError> {
        let link = self.link()?;
        required_blake3(blake3_hex)?;
        {
            let mut routes = link.routes.lock().unwrap();
            let route = routes
                .outgoing
                .get(&stream_id)
                .ok_or_else(|| invalid("unknown receive stream"))?;
            if !route.ready_to_finish.load(Ordering::Acquire) {
                return Err(invalid("close the completed receive writer before finishing").into());
            }
            routes.outgoing.remove(&stream_id);
        }
        let mut life = StreamLifetime::new(link.clone(), stream_id);
        let request = FileDataControl::FinishStream {
            stream_id,
            blake3_hex: blake3_hex.map(str::to_owned),
        };
        match link.call(self.next_id(), request).await? {
            FileDataControl::StreamFinished {
                stream_id: id,
                saved_path: Some(path),
            } if id == stream_id => {
                life.abort = false;
                Ok(path.into())
            }
            _ => Err(protocol("expected a matching saved file path")),
        }
    }

    pub async fn cleanup_partial(&self, task_id: &str) -> Result<(), IpcError> {
        let link = self.link()?;
        let request = FileDataControl::CleanupPartial {
            task_id: task_id.into(),
        };
        match link.call(self.next_id(), request).await? {
            FileDataControl::PartialCleaned { task_id: id } if id == task_id => Ok(()),
            _ => Err(protocol("expected matching partial cleanup response")),
        }
    }

    /// Runs after the host has verified the active companion and acquired the
    /// Conn #4 lease. Cancellation must include console and companion loss.
    pub async fn serve_connection<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
        &self,
        mut stream: S,
        mut reader: FrameReader,
        client: ValidatedPipeClient,
        lease_guard: ConnectionLeaseGuard,
        cancel: CancellationToken,
    ) -> Result<(), IpcError> {
        let hello = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(()),
            result = read_hello(&mut stream, &mut reader) => result?,
        };
        let (capabilities, receive_dir) = hello;
        let (link, outbound) = FileLink::new(&cancel);
        let _lifetime = LinkLifetime(link.clone());
        let id = lease_guard.connection_id();
        let hello = control(
            None,
            FileDataControl::HelloCapabilities {
                capabilities: vec![CAP_FILE_TRANSFER_V1.into()],
                receive_dir: None,
            },
        );
        // Enqueue the acknowledgment before exposing the transport to RPC callers.
        link.send(hello).await?;
        link.trim_read.store(
            capabilities.iter().any(|cap| cap == TRIM_READ),
            Ordering::Release,
        );
        link.live_checkpoint.store(
            capabilities.iter().any(|cap| cap == LIVE_CHECKPOINT),
            Ordering::Release,
        );
        link.batch_return.store(
            capabilities.iter().any(|cap| cap == BATCH_RETURN),
            Ordering::Release,
        );
        self.install(id, client, capabilities, receive_dir, Some(link.clone()))?;
        struct Detach<'a>(&'a ServiceFileDataHub, ConnectionId);
        impl Drop for Detach<'_> {
            fn drop(&mut self) {
                self.0.detach(self.1);
            }
        }
        let _detach = Detach(self, id);
        let pump = pump(stream, reader, &link, outbound, None);
        tokio::pin!(pump);
        tokio::select! {
            result = &mut pump => result,
            () = self.retry_pending_cleanup() => pump.await,
        }
    }
}

struct NativeFileDataBackend(Arc<ServiceFileDataHub>);

fn backend_error(error: IpcError) -> io::Error {
    match error {
        IpcError::NoInteractiveCompanion => companion_detached(),
        IpcError::Io(error) => error,
        error => io::Error::other(error),
    }
}

fn receive_error(error: IpcError) -> FileError {
    match error {
        IpcError::NoInteractiveCompanion => FileError::Interrupted,
        IpcError::Io(error) if error.kind() == io::ErrorKind::InvalidData => {
            FileError::IntegrityMismatch
        }
        _ => FileError::SaveFailed,
    }
}

impl ExternalFileTransferBackend for NativeFileDataBackend {
    fn attachment_id(&self) -> Option<u64> {
        self.0
            .current()
            .ok()
            .filter(|attachment| attachment.link.is_some())
            .map(|attachment| attachment.id)
    }

    fn receive_directory(&self) -> io::Result<Option<PathBuf>> {
        let active = self.0.current().map_err(backend_error)?;
        if active.link.is_none() {
            return Err(companion_detached());
        }
        Ok(active.receive_dir.lock().unwrap().path.clone())
    }

    fn set_receive_directory(&self, directory: Option<PathBuf>) -> FileBackendCall<'_, PathBuf> {
        Box::pin(async move {
            self.0
                .update_receive_dir(directory, true)
                .await
                .map_err(backend_error)?
                .ok_or_else(|| invalid("companion did not return a receive directory"))
        })
    }

    fn accept_inbound<'a>(
        &'a self,
        offer: &'a FileOffer,
        peer: &'a str,
    ) -> FileBackendCall<'a, ReceiveBody> {
        Box::pin(async move {
            let directory = self
                .receive_directory()?
                .ok_or_else(|| invalid("no receive directory configured"))?;
            self.accept_inbound_at(offer, peer, &directory).await
        })
    }

    fn accept_inbound_at<'a>(
        &'a self,
        offer: &'a FileOffer,
        peer: &'a str,
        directory: &'a Path,
    ) -> FileBackendCall<'a, ReceiveBody> {
        Box::pin(async move {
            if offer.selected_destination {
                return Err(invalid("Conn #4 requires the configured receive directory"));
            }
            let entry = FileDataOfferEntry {
                relative_path: offer.name.clone(),
                size_bytes: offer.size,
                directory: offer.tree_entries.is_some(),
            };
            if !self
                .0
                .offer_inbound(&offer.id, peer, vec![entry], offer.size)
                .await
                .map_err(backend_error)?
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "companion declined the file offer",
                ));
            }
            self.0
                .bind_receive_directory(&offer.id, directory, Some(offer.tree_entries.is_some()))
                .await
                .map_err(backend_error)?;
            Ok(Box::new(CompanionReceiveSink::new(self.0.clone(), offer.clone())?) as ReceiveBody)
        })
    }

    fn reopen_inbound<'a>(
        &'a self,
        checkpoint: &'a crate::file_transfer::ReceiveCheckpoint,
        directory: &'a Path,
        entries: &'a [crate::file_transfer::TreeEntry],
    ) -> FileBackendCall<'a, (ReceiveBody, sha2::Sha256)> {
        Box::pin(async move {
            use sha2::Digest;
            let offer = &checkpoint.identity.offer;
            self.0
                .bind_receive_directory(&offer.id, directory, Some(offer.tree_entries.is_some()))
                .await
                .map_err(backend_error)?;
            let mut sink = CompanionReceiveSink::new(self.0.clone(), offer.clone())?;
            let mut hash = sha2::Sha256::new();
            if offer.tree_entries.is_some() {
                sink.restore_tree(checkpoint, entries, &mut hash).await?;
            } else {
                sink.offset = checkpoint.offset;
                {
                    let (sha, blake) = sink
                        .verify_prefix(
                            Path::new(&offer.name),
                            checkpoint.offset,
                            &checkpoint.prefix,
                            true,
                        )
                        .await?;
                    hash = sha;
                    sink.hash = blake;
                }
            }
            if hex::encode(hash.clone().finalize()) != checkpoint.prefix {
                return Err(integrity("durable receive prefix does not match journal"));
            }
            Ok((Box::new(sink) as ReceiveBody, hash))
        })
    }

    fn recover_legacy<'a>(
        &'a self,
        task: &'a str,
        record: serde_json::Value,
        entries: &'a [serde_json::Value],
    ) -> FileBackendCall<'a, bool> {
        Box::pin(async move {
            self.0
                .recover_legacy(task, record, entries)
                .await
                .map_err(backend_error)
        })
    }

    fn lookup_published<'a>(
        &'a self,
        offer: &'a FileOffer,
        directory: &'a Path,
    ) -> FileBackendCall<'a, Option<PathBuf>> {
        Box::pin(async move {
            self.0
                .bind_receive_directory(&offer.id, directory, Some(offer.tree_entries.is_some()))
                .await
                .map_err(backend_error)?;
            self.0.lookup_published(offer).await.map_err(backend_error)
        })
    }

    fn cleanup_partial_at<'a>(
        &'a self,
        task: &'a str,
        directory: &'a Path,
    ) -> FileBackendCall<'a, ()> {
        Box::pin(async move {
            self.0
                .bind_receive_directory(task, directory, None)
                .await
                .map_err(backend_error)?;
            self.0.cleanup_partial(task).await.map_err(backend_error)
        })
    }

    fn cleanup_partial<'a>(&'a self, task: &'a str) -> FileBackendCall<'a, ()> {
        Box::pin(async move { self.0.cleanup_partial(task).await.map_err(backend_error) })
    }

    fn open_approved_send_stream<'a>(
        &'a self,
        share: &'a str,
        entry_index: u32,
        tree_entry: Option<u64>,
        path: &'a Path,
        offset: u64,
    ) -> FileBackendCall<'a, (u64, SendBody)> {
        Box::pin(async move {
            let stream = match tree_entry {
                Some(id) => {
                    self.0
                        .open_tree_send_stream(share, entry_index, id, path, offset)
                        .await
                }
                None => {
                    self.0
                        .open_send_stream(share, entry_index, path, offset)
                        .await
                }
            }
            .map_err(backend_error)?;
            Ok((stream.total_bytes, stream.reader))
        })
    }
}

/// The member protocol verifies SHA-256. Conn #4 independently verifies the
/// exact bytes accepted by its writer before the companion publishes them.
struct CompanionReceiveSink {
    hub: Arc<ServiceFileDataHub>,
    offer: FileOffer,
    attachment: Arc<FileLink>,
    stream: Option<FileDataReceiveStream>,
    offset: u64,
    hash: blake3::Hasher,
    saved: Option<PathBuf>,
    tree_paths: Vec<Option<PathBuf>>,
    current: Option<(PathBuf, crate::file_transfer::TreeKind)>,
}

impl CompanionReceiveSink {
    fn new(hub: Arc<ServiceFileDataHub>, offer: FileOffer) -> io::Result<Self> {
        let attachment = hub.link().map_err(backend_error)?;
        Ok(Self {
            hub,
            offer,
            attachment,
            stream: None,
            offset: 0,
            hash: blake3::Hasher::new(),
            saved: None,
            tree_paths: vec![Some(PathBuf::new())],
            current: None,
        })
    }

    fn require_attachment(&self) -> Result<(), FileError> {
        if self.attachment.cancel.is_cancelled() {
            Err(FileError::Interrupted)
        } else {
            Ok(())
        }
    }

    fn begin_tree_entry(
        &mut self,
        entry: &crate::file_transfer::TreeEntry,
    ) -> Result<(), FileError> {
        use crate::file_transfer::TreeKind;
        if entry.id != self.tree_paths.len() as u64 || !valid_component(&entry.name) {
            return Err(FileError::InvalidFile);
        }
        let parent = self
            .tree_paths
            .get(entry.parent as usize)
            .and_then(Option::as_ref)
            .ok_or(FileError::InvalidFile)?;
        let path = parent.join(&entry.name);
        relative_components(&path).map_err(|_| FileError::InvalidFile)?;
        self.tree_paths
            .push(if matches!(entry.kind, TreeKind::Directory) {
                Some(path.clone())
            } else {
                None
            });
        self.current = Some((path, entry.kind.clone()));
        self.offset = 0;
        self.hash = blake3::Hasher::new();
        Ok(())
    }

    async fn finish_tree_entry(&mut self) -> Result<(), FileError> {
        use crate::file_transfer::TreeKind;
        self.require_attachment()?;
        let (path, kind) = self.current.clone().ok_or(FileError::InvalidFile)?;
        match kind {
            TreeKind::Directory => self
                .hub
                .make_tree_directory(&self.offer.id, &path)
                .await
                .map_err(receive_error)?,
            TreeKind::File { size, .. } => {
                if size == 0 {
                    self.open_writer(&path, size).await?;
                }
                self.sync_writer(true).await?;
                self.hub
                    .verify_tree_file(&self.offer.id, &path, size, self.hash.finalize())
                    .await
                    .map_err(receive_error)?;
            }
        }
        self.current = None;
        self.offset = 0;
        Ok(())
    }

    async fn restore_tree(
        &mut self,
        checkpoint: &crate::file_transfer::ReceiveCheckpoint,
        entries: &[crate::file_transfer::TreeEntry],
        sha: &mut sha2::Sha256,
    ) -> io::Result<()> {
        use crate::file_transfer::TreeKind;
        use sha2::Digest;
        for entry in entries {
            self.begin_tree_entry(entry).map_err(io::Error::other)?;
            let (path, kind) = self.current.clone().expect("begun tree entry");
            let current = entry.id == checkpoint.next_entry && checkpoint.current_offset.is_some();
            match kind {
                TreeKind::Directory => {
                    *sha = sha2::Sha256::new();
                    if !current {
                        self.hub
                            .make_tree_directory(&self.offer.id, &path)
                            .await
                            .map_err(backend_error)?;
                    }
                }
                TreeKind::File { size, sha256 } => {
                    let bytes = if current {
                        checkpoint.file_offset()
                    } else {
                        size
                    };
                    let expected = if current { &checkpoint.prefix } else { &sha256 };
                    let (hash, blake) = self.verify_prefix(&path, bytes, expected, current).await?;
                    *sha = hash;
                    if current {
                        self.offset = bytes;
                        self.hash = blake;
                    } else {
                        self.hub
                            .verify_tree_file(&self.offer.id, &path, bytes, blake.finalize())
                            .await
                            .map_err(backend_error)?;
                    }
                }
            }
            if !current {
                self.current = None;
            }
        }
        Ok(())
    }

    async fn verify_prefix(
        &mut self,
        path: &Path,
        bytes: u64,
        prefix: &str,
        truncate: bool,
    ) -> io::Result<(sha2::Sha256, blake3::Hasher)> {
        use sha2::Digest;
        let mut sha = sha2::Sha256::new();
        let mut blake = blake3::Hasher::new();
        let mut lease = None;
        if bytes != 0 {
            let mut reader = if truncate && self.attachment.trim_read.load(Ordering::Acquire) {
                let relative_path = wire_path(path).map_err(backend_error)?;
                let stream = self
                    .hub
                    .open_read(0, |stream_id| FileDataControl::OpenTrimRead {
                        stream_id,
                        task_id: self.offer.id.clone(),
                        relative_path,
                        prefix_bytes: bytes,
                    })
                    .await
                    .map_err(backend_error)?;
                lease = Some(StreamLifetime::new(
                    self.attachment.clone(),
                    stream.stream_id,
                ));
                if stream.total_bytes != bytes {
                    return Err(integrity("trim read length mismatch"));
                }
                stream.reader
            } else {
                self.hub
                    .read_partial(&self.offer.id, path, bytes)
                    .await
                    .map_err(backend_error)?
            };
            let mut buffer = Zeroizing::new(vec![0; COLLAB_CHUNK_MAX_PAYLOAD]);
            let mut remaining = bytes;
            while remaining != 0 {
                let chunk = remaining.min(buffer.len() as u64) as usize;
                reader.read_exact(&mut buffer[..chunk]).await?;
                sha.update(&buffer[..chunk]);
                blake.update(&buffer[..chunk]);
                remaining -= chunk as u64;
            }
        }
        if hex::encode(sha.clone().finalize()) != prefix {
            return Err(integrity("durable receive prefix does not match journal"));
        }
        if let Some(mut lease) = lease {
            let request = FileDataControl::ConfirmTrim {
                stream_id: lease.id,
                task_id: self.offer.id.clone(),
                relative_path: wire_path(path).map_err(backend_error)?,
                bytes,
                blake3_hex: blake.finalize().to_hex().to_string(),
            };
            match self
                .attachment
                .call(self.hub.next_id(), request)
                .await
                .map_err(backend_error)?
            {
                FileDataControl::ReceiveCheckpointed => lease.abort = false,
                _ => return Err(integrity("expected a conditional trim acknowledgement")),
            }
        } else if truncate {
            // The read above checks the journal's prefix before discarding bytes
            // queued after its durable checkpoint. Only offset zero may have
            // no staging object yet.
            match self
                .hub
                .trim_partial(&self.offer.id, path, bytes, blake.finalize())
                .await
            {
                Ok(()) => (),
                Err(IpcError::Io(error))
                    if bytes == 0 && error.kind() == io::ErrorKind::NotFound =>
                {
                    ()
                }
                Err(error) => return Err(backend_error(error)),
            }
        }
        Ok((sha, blake))
    }

    fn file(&self) -> Result<(PathBuf, u64), FileError> {
        if self.offer.tree_entries.is_none() {
            return Ok((PathBuf::from(&self.offer.name), self.offer.size));
        }
        match &self.current {
            Some((path, crate::file_transfer::TreeKind::File { size, .. })) => {
                Ok((path.clone(), *size))
            }
            _ => Err(FileError::InvalidFile),
        }
    }

    async fn open_writer(&mut self, path: &Path, size: u64) -> Result<(), FileError> {
        self.require_attachment()?;
        if self.stream.is_none() {
            self.stream = Some(
                self.hub
                    .open_receive_stream(&self.offer.id, path, size, self.offset)
                    .await
                    .map_err(receive_error)?,
            );
        }
        Ok(())
    }

    async fn sync_writer(&mut self, close: bool) -> Result<(), FileError> {
        self.require_attachment()?;
        if let Some(stream) = &self.stream
            && self.attachment.live_checkpoint.load(Ordering::Acquire)
        {
            let (path, size) = self.file()?;
            if close && self.offset != size {
                return Err(FileError::IntegrityMismatch);
            }
            let stream_id = stream.stream_id;
            let request = FileDataControl::SyncReceive {
                stream_id,
                task_id: self.offer.id.clone(),
                relative_path: wire_path(&path).map_err(receive_error)?,
                offset: self.offset,
                close,
            };
            match self
                .attachment
                .call(self.hub.next_id(), request)
                .await
                .map_err(receive_error)?
            {
                FileDataControl::ReceiveSynced {
                    stream_id: id,
                    offset,
                } if id == stream_id && offset == self.offset => (),
                _ => return Err(FileError::IntegrityMismatch),
            }
            if close {
                let mut stream = self.stream.take().expect("live receive stream");
                stream
                    .writer
                    .shutdown()
                    .await
                    .map_err(|_| FileError::Interrupted)?;
                self.attachment.remove_stream(stream_id);
            }
        } else if let Some(mut stream) = self.stream.take() {
            let (path, size) = self.file()?;
            stream
                .writer
                .shutdown()
                .await
                .map_err(|_| FileError::Interrupted)?;
            self.hub
                .checkpoint_receive(
                    (self.offset == size).then_some(stream.stream_id),
                    &self.offer.id,
                    &path,
                    self.offset,
                )
                .await
                .map_err(receive_error)?;
        }
        Ok(())
    }
}

impl FileSink for CompanionReceiveSink {
    fn verify_tree(&mut self) -> FileFuture<'_, ()> {
        // The user process performs the handle walk in publish_tree, immediately
        // before writing the rename intent. Never attest a different attachment.
        Box::pin(async move {
            self.require_attachment()?;
            if self.current.is_some()
                || self.offer.tree_entries != Some((self.tree_paths.len() - 1) as u64)
            {
                return Err(FileError::IntegrityMismatch);
            }
            Ok(())
        })
    }

    fn begin_entry(&mut self, entry: &crate::file_transfer::TreeEntry) -> Result<(), FileError> {
        self.begin_tree_entry(entry)
    }

    fn finish_entry(&mut self) -> FileFuture<'_, ()> {
        Box::pin(self.finish_tree_entry())
    }

    fn write(&mut self, offset: u64, bytes: Vec<u8>) -> FileFuture<'_, ()> {
        Box::pin(async move {
            if offset != self.offset {
                return Err(FileError::UnknownTask);
            }
            let (path, size) = self.file()?;
            self.open_writer(&path, size).await?;
            let stream = self.stream.as_mut().expect("opened receive stream");
            stream.writer.write_all(&bytes).await.map_err(|error| {
                if self.hub.link().is_err() || error.kind() == io::ErrorKind::NotConnected {
                    FileError::Interrupted
                } else {
                    FileError::SaveFailed
                }
            })?;
            self.offset += bytes.len() as u64;
            self.hash.update(&bytes);
            Ok(())
        })
    }

    fn checkpoint(&mut self, offset: u64) -> FileFuture<'_, ()> {
        Box::pin(async move {
            if offset != self.offset {
                return Err(FileError::IntegrityMismatch);
            }
            self.sync_writer(false).await
        })
    }

    fn persist<'a>(
        &'a mut self,
        checkpoint: &'a crate::file_transfer::ReceiveCheckpoint,
    ) -> FileFuture<'a, ()> {
        Box::pin(async move {
            if checkpoint.file_offset() != self.offset {
                return Err(FileError::IntegrityMismatch);
            }
            self.sync_writer(false).await
        })
    }

    fn resume<'a>(&'a mut self, offset: u64, prefix: &'a str) -> FileFuture<'a, ()> {
        Box::pin(async move {
            if offset != self.offset {
                return Err(FileError::UnknownTask);
            }
            if self.offer.tree_entries.is_some()
                && !matches!(
                    &self.current,
                    Some((_, crate::file_transfer::TreeKind::File { .. }))
                )
            {
                return Ok(());
            }
            let (path, size) = self.file()?;
            // A real resume is a discontinuity. Queue the close behind accepted
            // data and before reopening the staging object for verification.
            if let Some(mut stream) = self.stream.take() {
                stream
                    .writer
                    .shutdown()
                    .await
                    .map_err(|_| FileError::Interrupted)?;
                if offset == size {
                    self.hub
                        .checkpoint_receive(Some(stream.stream_id), &self.offer.id, &path, offset)
                        .await
                        .map_err(receive_error)?;
                }
            }
            let (_, hash) = self
                .verify_prefix(&path, offset, prefix, true)
                .await
                .map_err(|error| {
                    if error.kind() == io::ErrorKind::NotConnected {
                        FileError::Interrupted
                    } else {
                        FileError::IntegrityMismatch
                    }
                })?;
            self.hash = hash;
            Ok(())
        })
    }

    fn save(&mut self) -> FileFuture<'_, String> {
        Box::pin(async move {
            self.require_attachment()?;
            let saved = if self.offer.tree_entries.is_some() {
                self.hub
                    .publish_tree(&self.offer.id, &self.offer.name)
                    .await
                    .map_err(receive_error)?
            } else {
                let (path, size) = self.file()?;
                self.open_writer(&path, size).await?;
                let mut stream = self.stream.take().expect("opened receive stream");
                stream
                    .writer
                    .shutdown()
                    .await
                    .map_err(|_| FileError::Interrupted)?;
                let digest = self.hash.finalize().to_hex().to_string();
                self.hub
                    .finish_receive_stream(stream.stream_id, Some(&digest))
                    .await
                    .map_err(receive_error)?
            };
            let name = saved
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or(FileError::SaveFailed)?
                .to_owned();
            self.tree_paths = Vec::new();
            self.saved = Some(saved);
            Ok(name)
        })
    }

    fn discard(&mut self) -> FileFuture<'_, ()> {
        Box::pin(async move {
            self.stream.take();
            self.hub
                .cleanup_partial(&self.offer.id)
                .await
                .map_err(receive_error)
        })
    }

    fn local_path(&self) -> Option<&Path> {
        self.saved.as_deref()
    }
}

async fn read_hello<S: AsyncRead + Unpin>(
    stream: &mut S,
    reader: &mut FrameReader,
) -> Result<(Vec<String>, Option<PathBuf>), IpcError> {
    match tokio::time::timeout(
        FRAME_TIMEOUT,
        reader.read_frame_with_limit(stream, MAX_HELLO_FRAME_BYTES),
    )
    .await
    .map_err(|_| IpcError::Timeout("file data capabilities"))??
    {
        IpcFrame::Control(ControlMessage::FileDataMessage {
            request_id: None,
            message:
                FileDataControl::HelloCapabilities {
                    capabilities,
                    receive_dir,
                },
        }) if capabilities.iter().any(|cap| cap == CAP_FILE_TRANSFER_V1) => {
            Ok((capabilities, receive_dir.map(PathBuf::from)))
        }
        IpcFrame::Control(ControlMessage::Shutdown { reason }) => Err(
            IpcError::UnauthorizedClient(reason.unwrap_or_else(|| "Conn #4 was rejected".into())),
        ),
        _ => Err(protocol("expected Conn #4 file transfer capabilities")),
    }
}

/// Medium-IL companion runner. Inbound I/O is confined to the configured
/// receive directory; outbound reads must match a user-selected share.
pub struct CompanionFileDataClient {
    storage: Arc<dyn CompanionFileStorageBackend>,
}

impl CompanionFileDataClient {
    pub fn new(storage: Arc<dyn CompanionFileStorageBackend>) -> Self {
        Self { storage }
    }

    /// Runs on a Conn #4 stream after the role-level Hello/Welcome.
    pub async fn run<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
        &self,
        mut stream: S,
        shutdown: CancellationToken,
    ) -> Result<(), IpcError> {
        let mut reader = FrameReader::new();
        let (receive_dir, chosen) = self
            .storage
            .receive_folder()
            .inspect_err(|error| warn_storage_error("receive_dir", error))?;
        let receive_dir = receive_dir.as_deref().map(wire_path).transpose()?;
        let mut capabilities = vec![CAP_FILE_TRANSFER_V1.into(), BATCH_RETURN.into()];
        if self.storage.exclusive_trim() {
            capabilities.push(TRIM_READ.into());
        }
        if self.storage.durable_flush() {
            capabilities.push(LIVE_CHECKPOINT.into());
        }
        if chosen {
            capabilities.push(RECEIVE_FOLDER_CHOSEN.into());
        }
        let hello = control(
            None,
            FileDataControl::HelloCapabilities {
                capabilities,
                receive_dir,
            },
        );
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => return Ok(()),
            result = async {
                write_frame_with_timeout(&mut stream, &hello, FRAME_TIMEOUT).await?;
                read_hello(&mut stream, &mut reader).await
            } => { result?; }
        }

        let (link, outbound) = FileLink::new(&shutdown);
        let _lifetime = LinkLifetime(link.clone());
        let (request_tx, request_rx) = mpsc::channel(COLLAB_MAX_INFLIGHT_RPCS + MAX_STREAMS);
        let mut commands = CompanionCommands::new(self.storage.clone(), link.clone());
        let result = {
            let serve = commands.serve(request_rx);
            tokio::pin!(serve);
            tokio::select! {
                result = pump(stream, reader, &link, outbound, Some(&request_tx)) => result,
                result = &mut serve => result,
            }
        };
        link.close();
        // Closing the routers lets receive workers drain chunks already
        // accepted on this pipe before flushing partials and dropping handles.
        if tokio::time::timeout(FRAME_TIMEOUT, commands.drain())
            .await
            .is_err()
        {
            return Err(IpcError::Timeout("companion file stream teardown"));
        }
        result
    }

    /// Records a local UI selection before the companion sends SubmitFileShare
    /// on Conn #1. No Conn #4 RPC can mint this approval.
    #[cfg(windows)]
    pub fn authorize_windows_companion_share_paths(
        peer: &str,
        paths: &[PathBuf],
    ) -> io::Result<()> {
        windows_share_sources().authorize(peer, paths)
    }

    /// The caller owns a fresh cancellation flag for each selection generation.
    #[cfg(windows)]
    pub async fn authorize_windows_companion_share_paths_async(
        peer: String,
        paths: Vec<PathBuf>,
        cancelled: Arc<AtomicBool>,
    ) -> io::Result<()> {
        static SCANS: Semaphore = Semaphore::const_new(2);
        let permit = SCANS.acquire().await.map_err(io::Error::other)?;
        filesystem(move || {
            let _permit = permit;
            windows_share_sources().authorize_cancellable(&peer, &paths, cancelled)
        })
        .await
    }

    #[cfg(windows)]
    pub async fn run_windows_companion_file_data_session(
        pipe_name: &str,
        receive_dir: Option<PathBuf>,
        shutdown: CancellationToken,
    ) -> Result<(), IpcError> {
        use super::{config, ipc, user_bridge};
        use ipc::ServicePipeConnectError;

        // The user pipe suffix is the validated SCM name, not a peer-supplied PID.
        let service_name = pipe_name
            .strip_prefix(r"\\.\pipe\MioCube.User.")
            .ok_or_else(|| protocol("invalid MioCube user pipe name"))?;
        config::validate_service_name(service_name).map_err(protocol)?;
        let connect = async {
            check_companion_integrity()?;
            let session_id = user_bridge::current_windows_session_id()
                .filter(|id| *id != 0)
                .ok_or_else(|| {
                    IpcError::UnauthorizedClient("Conn #4 requires a user session".into())
                })?;
            let (mut pipe, _) =
                ipc::connect_verified_service_pipe(service_name, pipe_name, Duration::from_secs(3))
                    .await
                    .map_err(|error| match error {
                        ServicePipeConnectError::NotRunning(_) => {
                            IpcError::UnauthorizedClient("MioCube service is not running".into())
                        }
                        ServicePipeConnectError::Pipe(err) => err,
                        ServicePipeConnectError::Changed { .. } => IpcError::UnauthorizedClient(
                            "MioCube service changed during Conn #4 connect".into(),
                        ),
                    })?;
            ipc::write_control_with_timeout(
                &mut pipe,
                &ControlMessage::Hello {
                    role: ipc::PipeRole::UserFileData,
                    pid: std::process::id(),
                    session_id,
                    protocol_version: ipc::IPC_VERSION,
                },
                FRAME_TIMEOUT,
            )
            .await?;
            match tokio::time::timeout(FRAME_TIMEOUT, ipc::read_control(&mut pipe))
                .await
                .map_err(|_| IpcError::Timeout("Conn #4 Welcome"))??
            {
                ControlMessage::Welcome {
                    protocol_version: ipc::IPC_VERSION,
                    ..
                } => Ok(pipe),
                ControlMessage::Welcome {
                    protocol_version, ..
                } => Err(IpcError::UnsupportedVersion(protocol_version)),
                ControlMessage::Shutdown { reason } => Err(IpcError::UnauthorizedClient(
                    reason.unwrap_or_else(|| "Conn #4 role was rejected".into()),
                )),
                _ => Err(protocol("expected Conn #4 Welcome")),
            }
        };
        let pipe = tokio::select! {
            biased;
            _ = shutdown.cancelled() => return Ok(()),
            result = connect => result?,
        };
        let storage = windows_file_storage(service_name)?;
        if let Some(path) = receive_dir.as_deref()
            && storage.receive_folder()? != (Some(path.to_owned()), true)
        {
            storage
                .set_receive_dir(Some(path))
                .await
                .inspect_err(|error| warn_storage_error("set_receive_dir", error))?;
        }
        Self::new(storage).run(pipe, shutdown).await
    }
}

#[cfg(windows)]
fn check_companion_integrity() -> Result<(), IpcError> {
    use std::{
        mem::size_of,
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        ptr,
    };
    use windows::Win32::System::SystemServices::{
        SECURITY_MANDATORY_HIGH_RID, SECURITY_MANDATORY_MEDIUM_RID,
    };
    use windows_sys::Win32::{
        Foundation::ERROR_INSUFFICIENT_BUFFER,
        Security::{
            GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation,
            TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenIntegrityLevel,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };

    let mut raw = ptr::null_mut();
    // SAFETY: this queries the current process and writes an owned token handle.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: OpenProcessToken succeeded and transferred an owned handle.
    let token = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut len = 0;
    // SAFETY: the empty query obtains the required allocation size.
    unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenIntegrityLevel,
            ptr::null_mut(),
            0,
            &mut len,
        )
    };
    let error = io::Error::last_os_error();
    if error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32)
        || (len as usize) < size_of::<TOKEN_MANDATORY_LABEL>()
    {
        return Err(error.into());
    }
    let mut label = vec![0usize; (len as usize).div_ceil(size_of::<usize>())];
    // SAFETY: label is aligned and has the required capacity. A successful
    // kernel query returns a mandatory-label SID within this allocation.
    let rid = unsafe {
        if GetTokenInformation(
            token.as_raw_handle(),
            TokenIntegrityLevel,
            label.as_mut_ptr().cast(),
            len,
            &mut len,
        ) == 0
        {
            return Err(io::Error::last_os_error().into());
        }
        let sid = (*label.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid;
        let count = *GetSidSubAuthorityCount(sid);
        if count == 0 {
            return Err(IpcError::UnauthorizedClient(
                "missing integrity level SID".into(),
            ));
        }
        *GetSidSubAuthority(sid, u32::from(count - 1))
    };
    if !(SECURITY_MANDATORY_MEDIUM_RID as u32..SECURITY_MANDATORY_HIGH_RID as u32).contains(&rid) {
        return Err(IpcError::UnauthorizedClient(
            "Conn #4 requires a medium-integrity companion".into(),
        ));
    }
    Ok(())
}

struct ReceiveJob {
    task: String,
    path: PathBuf,
    result: oneshot::Receiver<io::Result<()>>,
}

enum ReadSource {
    ApprovedShare,
    Partial(String),
    Saved,
}

struct TrimRead {
    task: String,
    path: String,
    bytes: u64,
    version: tree_fs::FileVersion,
    file: File,
    digest: Arc<Mutex<(u64, blake3::Hasher)>>,
}

impl TrimRead {
    fn confirm(self, expected: blake3::Hash, cancel: &CancellationToken) -> io::Result<()> {
        let (count, hash) = &*self.digest.lock().unwrap();
        storage_fs::partial_key(&self.file)?;
        if *count != self.bytes
            || hash.finalize() != expected
            || tree_fs::FileVersion::from_handle(&self.file, &self.file.metadata()?)?
                != self.version
        {
            return Err(integrity("staged prefix changed during readback"));
        }
        if cancel.is_cancelled() {
            return Err(stream_closed());
        }
        self.file.set_len(self.bytes)?;
        self.file.sync_all()
    }
}

struct HashingReader {
    file: tokio::fs::File,
    digest: Arc<Mutex<(u64, blake3::Hasher)>>,
}

impl AsyncRead for HashingReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let start = buf.filled().len();
        ready!(Pin::new(&mut self.file).poll_read(cx, buf))?;
        let bytes = &buf.filled()[start..];
        let mut digest = self.digest.lock().unwrap();
        digest.0 += bytes.len() as u64;
        digest.1.update(bytes);
        Poll::Ready(Ok(()))
    }
}

struct PartialReadJob {
    task: String,
    done: oneshot::Receiver<()>,
}

struct LegacyRecovery {
    record: serde_json::Value,
    entries: Vec<serde_json::Value>,
}

// Both ends agree on which operations wait on a task-owned writer or
// durable storage. The request queue never waits for a barrier to finish.
fn storage_barrier(message: &FileDataControl) -> bool {
    use FileDataControl::*;
    matches!(
        message,
        SyncReceive { .. }
            | CheckpointReceive { .. }
            | ConfirmTrim { .. }
            | AbortStream { .. }
            | FinishStream { .. }
            | VerifyTreeFile { .. }
            | PublishTree { .. }
            | TrimPartial { .. }
            | CleanupPartial { .. }
            | RecoverLegacyPage { last: true, .. }
    )
}

struct BarrierResult {
    key: String,
    writers: HashMap<u64, ReceiveJob>,
    result: Result<(), IpcError>,
}

struct CompanionCommands {
    storage: Arc<dyn CompanionFileStorageBackend>,
    link: Arc<FileLink>,
    receives: HashMap<u64, ReceiveJob>,
    partial_reads: HashMap<u64, PartialReadJob>,
    trims: HashMap<u64, TrimRead>,
    legacy: HashMap<String, LegacyRecovery>,
    shares: HashMap<String, usize>,
    jobs: JoinSet<()>,
    verification: JoinSet<BarrierResult>,
}

impl CompanionCommands {
    fn new(storage: Arc<dyn CompanionFileStorageBackend>, link: Arc<FileLink>) -> Self {
        Self {
            storage,
            link,
            receives: HashMap::new(),
            partial_reads: HashMap::new(),
            trims: HashMap::new(),
            legacy: HashMap::new(),
            shares: HashMap::new(),
            jobs: JoinSet::new(),
            verification: JoinSet::new(),
        }
    }

    // The barrier owns the writer until its reply has entered the FIFO.
    // Queued commands for other tasks may pass it, never commands for this task.
    fn task_key<'a>(&'a self, message: &'a FileDataControl) -> Option<&'a str> {
        use FileDataControl::*;
        match message {
            BindReceiveDirectory { task_id, .. }
            | MakeTreeDirectory { task_id, .. }
            | VerifyTreeFile { task_id, .. }
            | PublishTree { task_id, .. }
            | OpenTrimRead { task_id, .. }
            | ConfirmTrim { task_id, .. }
            | OpenPartialRead { task_id, .. }
            | TrimPartial { task_id, .. }
            | RecoverLegacyPage { task_id, .. }
            | LookupPublished { task_id, .. }
            | OpenSavedRead { task_id, .. }
            | SyncReceive { task_id, .. }
            | CheckpointReceive { task_id, .. }
            | OpenReceiveStream { task_id, .. }
            | CleanupPartial { task_id } => Some(task_id),
            FinishStream { stream_id, .. } | AbortStream { stream_id, .. } => {
                self.receives.get(stream_id).map(|job| job.task.as_str())
            }
            _ => None,
        }
    }

    async fn serve(&mut self, mut requests: mpsc::Receiver<Request>) -> Result<(), IpcError> {
        use FileDataControl::*;
        let cancel = self.link.cancel.clone();
        let permits = Arc::new(Semaphore::new(crate::file_transfer::ACTIVE_TASKS));
        let mut borrowed = HashMap::<u64, String>::new();
        let mut busy = HashSet::<String>::new();
        let mut waiting = VecDeque::<Request>::new();
        loop {
            if cancel.is_cancelled() {
                return Ok(());
            }
            let ready = waiting.iter().position(|(_, message)| match message {
                FileDataControl::AbortStream { stream_id, .. }
                | FileDataControl::FinishStream { stream_id, .. }
                | FileDataControl::SyncReceive { stream_id, .. }
                | FileDataControl::CheckpointReceive {
                    stream_id: Some(stream_id),
                    ..
                }
                | FileDataControl::OpenReceiveStream { stream_id, .. }
                    if borrowed.contains_key(stream_id) =>
                {
                    false
                }
                _ => self.task_key(message).is_none_or(|key| !busy.contains(key)),
            });
            let (id, message) = if let Some(index) = ready {
                waiting.remove(index).unwrap()
            } else {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Ok(()),
                    Some(result) = self.verification.join_next(), if !self.verification.is_empty() => {
                        let finished = result.map_err(io::Error::other)?;
                        finished.result?;
                        busy.remove(&finished.key);
                        borrowed.retain(|_, task| *task != finished.key);
                        self.receives.extend(finished.writers);
                        continue;
                    }
                    Some(result) = self.jobs.join_next(), if !self.jobs.is_empty() => {
                        result.map_err(io::Error::other)?;
                        continue;
                    }
                    request = requests.recv(), if waiting.len() < COLLAB_MAX_INFLIGHT_RPCS + MAX_STREAMS => match request {
                        Some(request) => {
                            waiting.push_back(request);
                            continue;
                        }
                        None => return Ok(()),
                    },
                }
            };
            if storage_barrier(&message)
                && let Some(key) = self.task_key(&message).map(str::to_owned)
            {
                if busy.len() >= COLLAB_MAX_INFLIGHT_RPCS {
                    return Err(protocol("too many pending file barriers"));
                }
                let mut worker = Self::new(self.storage.clone(), self.link.clone());
                let writers: Vec<_> = self
                    .receives
                    .iter()
                    .filter(|(_, job)| job.task == key)
                    .map(|(&id, _)| id)
                    .collect();
                for stream in writers {
                    borrowed.insert(stream, key.clone());
                    worker
                        .receives
                        .insert(stream, self.receives.remove(&stream).unwrap());
                }
                let stop_reads = matches!(
                    message,
                    PublishTree { .. }
                        | FinishStream { .. }
                        | TrimPartial { .. }
                        | CleanupPartial { .. }
                );
                if stop_reads {
                    self.trims.retain(|_, read| read.task != key);
                    let reads: Vec<_> = self
                        .partial_reads
                        .iter()
                        .filter(|(_, job)| job.task == key)
                        .map(|(&id, _)| id)
                        .collect();
                    for stream in reads {
                        worker
                            .partial_reads
                            .insert(stream, self.partial_reads.remove(&stream).unwrap());
                    }
                }
                if let ConfirmTrim { stream_id, .. } = &message
                    && self
                        .trims
                        .get(stream_id)
                        .is_some_and(|read| read.task == key)
                {
                    worker
                        .trims
                        .insert(*stream_id, self.trims.remove(stream_id).unwrap());
                }
                if matches!(message, RecoverLegacyPage { .. })
                    && let Some(pending) = self.legacy.remove(&key)
                {
                    worker.legacy.insert(key.clone(), pending);
                }
                busy.insert(key.clone());
                let permits = permits.clone();
                self.verification.spawn(async move {
                    let result = tokio::select! {
                        biased;
                        _ = worker.link.cancel.clone().cancelled_owned() => Ok(()),
                        result = async {
                            let _permit = permits.acquire().await.map_err(io::Error::other)?;
                            if stop_reads {
                                worker.stop_partial_reads(&key).await;
                            }
                            worker.execute(id, message).await
                        } => result,
                    };
                    BarrierResult {
                        key,
                        writers: std::mem::take(&mut worker.receives),
                        result,
                    }
                });
            } else {
                if matches!(message, OpenReceiveStream { .. })
                    && self.receives.len() + borrowed.len() >= MAX_STREAMS
                    && let Some(id) = id
                {
                    self.reply(
                        id,
                        Error {
                            request_id: id,
                            code: "FILE_IO_FAILED".into(),
                            message: "too many pending receive streams".into(),
                        },
                    )
                    .await?;
                    continue;
                }
                self.execute(id, message).await?;
            }
        }
    }

    async fn execute(&mut self, id: Option<u64>, message: FileDataControl) -> Result<(), IpcError> {
        let result = self.handle(id, message).await;
        if let (Some(id), Err(error)) = (id, result) {
            let code = match error.kind() {
                io::ErrorKind::InvalidInput => "INVALID_INPUT",
                io::ErrorKind::PermissionDenied => "PERMISSION_DENIED",
                io::ErrorKind::NotFound => "NOT_FOUND",
                io::ErrorKind::InvalidData => "INVALID_DATA",
                _ => "FILE_IO_FAILED",
            };
            self.reply(
                id,
                FileDataControl::Error {
                    request_id: id,
                    code: code.into(),
                    message: error.to_string(),
                },
            )
            .await?;
        }
        Ok(())
    }

    async fn reply(&self, id: u64, message: FileDataControl) -> io::Result<()> {
        self.link
            .send(control(Some(id), message))
            .await
            .map_err(io::Error::other)
    }

    async fn handle(
        &mut self,
        request_id: Option<u64>,
        message: FileDataControl,
    ) -> io::Result<()> {
        use FileDataControl::*;

        let Some(request_id) = request_id else {
            if let AbortStream { stream_id, .. } = message {
                self.link.remove_stream(stream_id);
                self.trims.remove(&stream_id);
                if let Some(job) = self.receives.remove(&stream_id) {
                    // Drain prior chunks before accepting a resume of the same file.
                    let _ = job.result.await;
                }
            }
            return Ok(());
        };

        let response = match message {
            SetReceiveDir { path } => {
                let path = self
                    .storage
                    .set_receive_dir(path.as_deref().map(Path::new))
                    .await
                    .inspect_err(|error| warn_storage_error("set_receive_dir", error))?;
                ReceiveDirSet {
                    path: path
                        .as_deref()
                        .map(wire_path)
                        .transpose()
                        .map_err(io::Error::other)?,
                }
            }
            OfferInbound {
                task_id,
                files,
                total_bytes,
                ..
            } => {
                // The host applies peer policy and collects any required local
                // approval. This reply reports storage admission, not peer authorization.
                let check = self.check_offer(&task_id, &files, total_bytes);
                OfferDecision {
                    task_id,
                    accepted: check.is_ok(),
                    error: check.err().map(|err| err.to_string()),
                }
            }
            SubmitShare { peer, paths } => {
                let paths: Vec<_> = paths.into_iter().map(PathBuf::from).collect();
                let task_id = self.storage.record_share(&peer, &paths)?;
                self.shares.insert(task_id.clone(), paths.len());
                ShareSubmitted { task_id }
            }
            OpenSendStream {
                stream_id,
                task_id,
                entry_index,
                path,
                offset,
            } => {
                self.require_share(&task_id)?;
                let (total, reader) = self
                    .storage
                    .open_approved_send(&task_id, entry_index, None, Path::new(&path), offset)
                    .await?;
                return self
                    .start_read(
                        request_id,
                        stream_id,
                        ReadSource::ApprovedShare,
                        reader,
                        offset,
                        total,
                    )
                    .await;
            }
            OpenTreeSendStream {
                stream_id,
                share_id,
                entry_index,
                tree_entry,
                path,
                offset,
            } => {
                self.require_share(&share_id)?;
                let (total, reader) = self
                    .storage
                    .open_approved_send(
                        &share_id,
                        entry_index,
                        Some(tree_entry),
                        Path::new(&path),
                        offset,
                    )
                    .await?;
                return self
                    .start_read(
                        request_id,
                        stream_id,
                        ReadSource::ApprovedShare,
                        reader,
                        offset,
                        total,
                    )
                    .await;
            }
            DescribeShareEntry {
                share_id,
                entry_index,
                path,
                start,
            } => {
                self.require_share(&share_id)?;
                let storage = self.storage.clone();
                let (size, tree_entries, entries) = filesystem(move || {
                    storage.describe_share_entry(&share_id, entry_index, Path::new(&path), start)
                })
                .await?;
                ShareEntryDescription {
                    size,
                    tree_entries,
                    entries,
                }
            }
            ReleaseShareEntry {
                share_id,
                entry_index,
            } => {
                self.return_entry(&share_id, entry_index);
                ShareEntryReleased
            }
            ReleaseShareEntries { share_id, indices } => {
                if indices.is_empty() || indices.len() > 128 {
                    return Err(invalid("invalid source return batch"));
                }
                for index in indices {
                    self.return_entry(&share_id, index);
                }
                ShareEntryReleased
            }
            BindReceiveDirectory {
                task_id,
                directory,
                tree,
            } => {
                self.storage
                    .bind_receive_directory(&task_id, Path::new(&directory), tree)
                    .inspect_err(|error| warn_storage_error("bind_receive_directory", error))?;
                ReceiveDirectoryBound
            }
            MakeTreeDirectory {
                task_id,
                relative_path,
            } => {
                self.storage
                    .make_tree_directory(&task_id, Path::new(&relative_path))
                    .await
                    .inspect_err(|error| warn_storage_error("make_tree_directory", error))?;
                TreeEntryReady
            }
            VerifyTreeFile {
                task_id,
                relative_path,
                size,
                blake3_hex,
            } => {
                let digest = required_blake3(Some(&blake3_hex))?;
                self.storage
                    .verify_tree_file(
                        &task_id,
                        Path::new(&relative_path),
                        size,
                        digest,
                        &self.link.cancel,
                    )
                    .await
                    .inspect_err(|error| warn_storage_error("verify_tree_file", error))?;
                TreeEntryReady
            }
            PublishTree { task_id, name } => {
                self.stop_partial_reads(&task_id).await;
                let saved = self
                    .storage
                    .publish_tree(&task_id, &name, &self.link.cancel)
                    .await
                    .inspect_err(|error| warn_storage_error("publish_tree", error))?;
                TreePublished {
                    saved_path: wire_path(&saved).map_err(io::Error::other)?,
                }
            }
            SyncReceive {
                stream_id,
                task_id,
                relative_path,
                offset,
                close,
            } => {
                let job = self
                    .receives
                    .get(&stream_id)
                    .ok_or_else(|| invalid("unknown receive stream"))?;
                if !self.storage.durable_flush()
                    || job.task != task_id
                    || job.path != Path::new(&relative_path)
                {
                    return Err(invalid("receive stream does not match barrier"));
                }
                let (done, ack) = oneshot::channel();
                {
                    let routes = self.link.routes.lock().unwrap();
                    let route = routes.incoming.get(&stream_id).ok_or_else(stream_closed)?;
                    if route.next != offset || (close && route.end != offset) {
                        return Err(invalid("invalid receive barrier offset"));
                    }
                    route
                        .frames
                        .try_send(Inbound::Sync(offset, done))
                        .map_err(|_| stream_closed())?;
                }
                ack.await.map_err(io::Error::other)??;
                if close {
                    self.link.remove_stream(stream_id);
                    let job = self.receives.remove(&stream_id).unwrap();
                    job.result.await.map_err(io::Error::other)??;
                }
                ReceiveSynced { stream_id, offset }
            }
            CheckpointReceive {
                stream_id,
                task_id,
                relative_path,
                offset,
            } => {
                if let Some(id) = stream_id {
                    let job = self
                        .receives
                        .remove(&id)
                        .ok_or_else(|| invalid("unknown receive stream"))?;
                    self.link.remove_stream(id);
                    if job.task != task_id || job.path != Path::new(&relative_path) {
                        return Err(invalid("receive stream does not match checkpoint"));
                    }
                    job.result.await.map_err(io::Error::other)??;
                }
                self.storage
                    .checkpoint_receive(&task_id, Path::new(&relative_path), offset)
                    .await
                    .inspect_err(|error| warn_storage_error("checkpoint_receive", error))?;
                ReceiveCheckpointed
            }
            OpenTrimRead {
                stream_id,
                task_id,
                relative_path,
                prefix_bytes,
            } => {
                if !self.storage.exclusive_trim()
                    || prefix_bytes == 0
                    || self.trims.len() >= MAX_STREAMS
                    || self.trims.contains_key(&stream_id)
                {
                    return Err(invalid("invalid trim read"));
                }
                let file = self
                    .storage
                    .open_trim(&task_id, Path::new(&relative_path))
                    .await?;
                let (file, reader, version) = filesystem(move || {
                    let version = tree_fs::FileVersion::from_handle(&file, &file.metadata()?)?;
                    if version.size < prefix_bytes {
                        return Err(integrity("checkpoint exceeds staging length"));
                    }
                    let reader = file.try_clone()?;
                    Ok((file, reader, version))
                })
                .await?;
                let digest = Arc::new(Mutex::new((0, blake3::Hasher::new())));
                let reader = HashingReader {
                    file: tokio::fs::File::from_std(reader),
                    digest: digest.clone(),
                };
                self.trims.insert(
                    stream_id,
                    TrimRead {
                        task: task_id.clone(),
                        path: relative_path,
                        bytes: prefix_bytes,
                        file,
                        version,
                        digest,
                    },
                );
                let result = self
                    .start_read(
                        request_id,
                        stream_id,
                        ReadSource::Partial(task_id),
                        Box::new(reader),
                        0,
                        prefix_bytes,
                    )
                    .await;
                if result.is_err() {
                    self.trims.remove(&stream_id);
                }
                return result;
            }
            ConfirmTrim {
                stream_id,
                task_id,
                relative_path,
                bytes,
                blake3_hex,
            } => {
                let read = self
                    .trims
                    .remove(&stream_id)
                    .ok_or_else(|| invalid("unknown trim read"))?;
                if read.task != task_id || read.path != relative_path || read.bytes != bytes {
                    return Err(invalid("trim read identity mismatch"));
                }
                let digest = required_blake3(Some(&blake3_hex))?;
                let cancel = self.link.cancel.clone();
                filesystem(move || read.confirm(digest, &cancel)).await?;
                ReceiveCheckpointed
            }
            OpenPartialRead {
                stream_id,
                task_id,
                relative_path,
                prefix_bytes,
            } => {
                let reader = self
                    .storage
                    .open_partial_read(&task_id, Path::new(&relative_path), prefix_bytes)
                    .await
                    .inspect_err(|error| warn_storage_error("open_partial_read", error))?;
                return self
                    .start_read(
                        request_id,
                        stream_id,
                        ReadSource::Partial(task_id),
                        reader,
                        0,
                        prefix_bytes,
                    )
                    .await;
            }
            TrimPartial {
                task_id,
                relative_path,
                bytes,
                blake3_hex,
            } => {
                let digest = required_blake3(Some(&blake3_hex))?;
                self.storage
                    .trim_partial(
                        &task_id,
                        Path::new(&relative_path),
                        bytes,
                        digest,
                        &self.link.cancel,
                    )
                    .await
                    .inspect_err(|error| warn_storage_error("trim_partial", error))?;
                ReceiveCheckpointed
            }
            RecoverLegacyPage {
                task_id,
                record,
                entries,
                last,
            } => {
                task_component(&task_id)?;
                if entries.len() > 128 {
                    return Err(invalid("legacy recovery page exceeds entry bound"));
                }
                if let Some(record) = record {
                    if self.legacy.len() >= MAX_STREAMS && !self.legacy.contains_key(&task_id) {
                        return Err(invalid("too many legacy tasks in recovery"));
                    }
                    self.legacy.insert(
                        task_id.clone(),
                        LegacyRecovery {
                            record,
                            entries: Vec::new(),
                        },
                    );
                }
                let pending = self
                    .legacy
                    .get_mut(&task_id)
                    .ok_or_else(|| invalid("unknown legacy recovery"))?;
                if pending.entries.len() as u64 + entries.len() as u64
                    > crate::file_transfer::MAX_TREE_ENTRIES + 1
                {
                    self.legacy.remove(&task_id);
                    return Err(invalid("legacy recovery manifest exceeds entry bound"));
                }
                pending.entries.extend(entries);
                let recovered = if last {
                    let recovery = self.legacy.remove(&task_id).expect("pending recovery");
                    Some(
                        filesystem(move || {
                            crate::native_file_transfer::recover_legacy_storage(
                                &task_id,
                                recovery.record,
                                recovery.entries,
                            )
                        })
                        .await
                        .inspect_err(|error| warn_storage_error("recover_legacy", error))?,
                    )
                } else {
                    None
                };
                LegacyRecoveryProgress { recovered }
            }
            LookupPublished {
                task_id,
                name,
                size,
                tree,
            } => {
                let path = self
                    .storage
                    .lookup_published(&task_id, &name, size, tree)
                    .await
                    .inspect_err(|error| warn_storage_error("lookup_published", error))?;
                PublishedPath {
                    path: path
                        .as_deref()
                        .map(wire_path)
                        .transpose()
                        .map_err(io::Error::other)?,
                }
            }
            OpenSavedRead {
                stream_id,
                task_id,
                path,
                receipt,
            } => {
                let (total, reader) = self
                    .storage
                    .open_saved(&task_id, Path::new(&path), &receipt)
                    .await
                    .inspect_err(|error| warn_storage_error("open_saved", error))?;
                return self
                    .start_read(request_id, stream_id, ReadSource::Saved, reader, 0, total)
                    .await;
            }
            OpenReceiveStream {
                stream_id,
                task_id,
                relative_path,
                expected_bytes,
                offset,
            } => {
                let path = PathBuf::from(relative_path);
                if self.receives.contains_key(&stream_id)
                    || self
                        .receives
                        .values()
                        .any(|job| job.task == task_id && job.path == path)
                {
                    return Err(io::Error::other("file already has an open receive stream"));
                }
                if offset > expected_bytes {
                    return Err(invalid("resume offset exceeds expected file length"));
                }
                let frames = self
                    .link
                    .incoming(stream_id, offset, expected_bytes)
                    .map_err(io::Error::other)?;
                let writer = match self
                    .storage
                    .open_receive(&task_id, &path, expected_bytes, offset)
                    .await
                    .inspect_err(|error| warn_storage_error("open_receive", error))
                {
                    Ok((written_bytes, writer)) if written_bytes == offset => writer,
                    result => {
                        self.link.remove_stream(stream_id);
                        return Err(result.err().unwrap_or_else(|| {
                            invalid("partial length does not match resume offset")
                        }));
                    }
                };
                let (done, result) = oneshot::channel();
                self.receives.insert(
                    stream_id,
                    ReceiveJob {
                        task: task_id,
                        path,
                        result,
                    },
                );
                self.reply(
                    request_id,
                    StreamOpened {
                        stream_id,
                        progress: FileDataStreamOpened::Receive {
                            written_bytes: offset,
                        },
                    },
                )
                .await?;
                if let Some(frame) = self.link.grant(stream_id, COLLAB_WINDOW_CHUNKS) {
                    self.link.send(frame).await.map_err(io::Error::other)?;
                }
                let link = self.link.clone();
                self.jobs.spawn(async move {
                    let result =
                        receive_file(&link, stream_id, frames, writer, offset, expected_bytes)
                            .await;
                    if let Err(error) = &result
                        && error.kind() != io::ErrorKind::UnexpectedEof
                    {
                        link.abort_stream(stream_id, error.to_string());
                    }
                    let _ = done.send(result);
                });
                return Ok(());
            }
            FinishStream {
                stream_id,
                blake3_hex,
            } => {
                required_blake3(blake3_hex.as_deref())?;
                let job = self
                    .receives
                    .remove(&stream_id)
                    .ok_or_else(|| invalid("unknown receive stream"))?;
                self.link.remove_stream(stream_id);
                job.result.await.map_err(io::Error::other)??;
                self.stop_partial_reads(&job.task).await;
                let path = self
                    .storage
                    .finish_receive(&job.task, &job.path, blake3_hex.as_deref())
                    .await
                    .inspect_err(|error| warn_storage_error("finish_receive", error))?;
                StreamFinished {
                    stream_id,
                    saved_path: Some(wire_path(&path).map_err(io::Error::other)?),
                }
            }
            CleanupPartial { task_id } => {
                let streams: Vec<_> = self
                    .receives
                    .iter()
                    .filter(|(_, job)| job.task == task_id)
                    .map(|(id, _)| *id)
                    .collect();
                for id in streams {
                    self.link
                        .abort_stream(id, "partial cleanup requested".into());
                    let _ = self.receives.remove(&id).unwrap().result.await;
                }
                self.stop_partial_reads(&task_id).await;
                self.storage
                    .cleanup_partial(&task_id)
                    .await
                    .inspect_err(|error| warn_storage_error("cleanup_partial", error))?;
                PartialCleaned { task_id }
            }
            _ => return Err(invalid("unexpected companion file data request")),
        };
        self.reply(request_id, response).await
    }

    fn return_entry(&mut self, share: &str, index: u32) {
        if let Some(remaining) = self.shares.get_mut(share)
            && self.storage.release_share_entry(share, index)
        {
            *remaining -= 1;
            if *remaining == 0 {
                self.shares.remove(share);
            }
        }
    }

    fn require_share(&self, id: &str) -> io::Result<()> {
        if self.shares.contains_key(id) {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "share is not approved on this attachment",
            ))
        }
    }

    async fn start_read(
        &mut self,
        request_id: u64,
        stream_id: u64,
        source: ReadSource,
        reader: FileDataReader,
        offset: u64,
        total_bytes: u64,
    ) -> io::Result<()> {
        if total_bytes < offset {
            return Err(incomplete());
        }
        let route = self.link.outgoing(stream_id).map_err(io::Error::other)?;
        self.reply(
            request_id,
            FileDataControl::StreamOpened {
                stream_id,
                progress: FileDataStreamOpened::Send { total_bytes },
            },
        )
        .await?;
        let (operation, done) = match source {
            ReadSource::ApprovedShare => (None, None),
            ReadSource::Saved => (Some("read_saved"), None),
            ReadSource::Partial(task) => {
                self.prune_partial_reads();
                let (done, result) = oneshot::channel();
                self.partial_reads
                    .insert(stream_id, PartialReadJob { task, done: result });
                (Some("read_partial"), Some(done))
            }
        };
        let link = self.link.clone();
        self.jobs.spawn(async move {
            let transfer = send_file(
                &link,
                &route,
                stream_id,
                reader,
                offset,
                total_bytes,
                operation,
            );
            let result = if done.is_some() {
                // Let any in-flight disk read complete before releasing the staging handle.
                transfer.await
            } else {
                tokio::select! {
                    biased;
                    _ = route.cancel.cancelled() => Ok(()),
                    result = transfer => result,
                }
            };
            match result {
                Ok(()) => link.remove_stream(stream_id),
                Err(error) => link.abort_stream(stream_id, error.to_string()),
            }
            if let Some(done) = done {
                let _ = done.send(());
            }
        });
        Ok(())
    }

    fn prune_partial_reads(&mut self) {
        self.partial_reads.retain(|_, job| {
            matches!(
                job.done.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            )
        });
    }

    async fn stop_partial_reads(&mut self, task: &str) {
        self.trims.retain(|_, read| read.task != task);
        self.prune_partial_reads();
        let streams: Vec<_> = self
            .partial_reads
            .iter()
            .filter(|(_, job)| job.task == task)
            .map(|(id, _)| *id)
            .collect();
        for id in streams {
            self.link.abort_stream(id, "staged file read closed".into());
            let _ = self.partial_reads.remove(&id).unwrap().done.await;
        }
    }

    fn check_offer(
        &self,
        task_id: &str,
        files: &[FileDataOfferEntry],
        total: u64,
    ) -> io::Result<()> {
        task_component(task_id)?;
        if self
            .storage
            .receive_dir()
            .inspect_err(|error| warn_storage_error("receive_dir", error))?
            .is_none()
        {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no receive directory configured",
            ));
        }
        let mut sum = 0u64;
        for entry in files {
            relative_components(Path::new(&entry.relative_path))?;
            if !entry.directory {
                sum = sum
                    .checked_add(entry.size_bytes)
                    .ok_or_else(|| invalid("file offer size overflow"))?;
            }
        }
        if files.is_empty() || sum > total {
            return Err(invalid("file offer does not match its declared size"));
        }
        Ok(())
    }

    async fn drain(&mut self) {
        while self.verification.join_next().await.is_some() {}
        while self.jobs.join_next().await.is_some() {}
    }
}

impl Drop for CompanionCommands {
    fn drop(&mut self) {
        for share_id in self.shares.keys() {
            self.storage.release_share(share_id);
        }
    }
}

async fn send_file(
    link: &FileLink,
    route: &Outgoing,
    id: u64,
    mut reader: FileDataReader,
    mut offset: u64,
    end: u64,
    operation: Option<&'static str>,
) -> Result<(), IpcError> {
    if offset == end {
        return Ok(());
    }
    let send = |frame| async move {
        tokio::select! {
            biased;
            _ = route.cancel.cancelled() => Ok(()),
            result = link.send(frame) => result,
        }
    };
    let mut bytes = Zeroizing::new(vec![0; COLLAB_CHUNK_MAX_PAYLOAD]);
    let last = loop {
        let permit = tokio::select! {
            biased;
            _ = route.cancel.cancelled() => return Ok(()),
            permit = route.credits.acquire() => permit.map_err(|_| stream_closed())?,
        };
        let count = (end - offset).min(bytes.len() as u64) as usize;
        reader
            .read_exact(&mut bytes[..count])
            .await
            .inspect_err(|error| {
                if let Some(operation) = operation {
                    warn_storage_error(operation, error);
                }
            })?;
        let frame = chunk(id, offset, FileChunkSubkind::SendRead, &bytes[..count])?;
        permit.forget();
        offset += count as u64;
        if offset == end {
            break frame;
        }
        send(frame).await?;
    };
    // The consumer can publish the partial as soon as it receives this frame.
    drop(reader);
    send(last).await
}

async fn receive_file(
    link: &FileLink,
    id: u64,
    mut frames: mpsc::Receiver<Inbound>,
    mut writer: FileDataWriter,
    mut offset: u64,
    end: u64,
) -> io::Result<()> {
    let transfer = async {
        let mut consumed = 0;
        while let Some(frame) = frames.recv().await {
            let payload = match frame {
                Inbound::Data(payload) => payload,
                Inbound::Sync(expected, done) => {
                    if offset != expected {
                        return Err(integrity("writer offset differs from barrier"));
                    }
                    writer.flush().await?;
                    let _ = done.send(Ok(()));
                    continue;
                }
            };
            let bytes = payload.payload();
            writer
                .write_all(bytes)
                .await
                .inspect_err(|error| warn_storage_error("write_receive", error))?;
            offset += bytes.len() as u64;
            consumed += 1;
            if consumed == COLLAB_REPLENISH_THRESHOLD {
                if let Some(frame) = link.grant(id, consumed) {
                    // On disconnect, still drain already-admitted data to disk.
                    let _ = link.send(frame).await;
                }
                consumed = 0;
            }
        }
        if offset != end {
            return Err(incomplete());
        }
        Ok(())
    }
    .await;
    let flush = writer
        .shutdown()
        .await
        .inspect_err(|error| warn_storage_error("flush_receive", error));
    // The result lets the command handler reopen, publish or delete the file.
    drop(writer);
    transfer.and(flush)
}

/// Companion filesystem operations. Receive operations must reject traversal
/// and symlinks/reparse points without resolving outside the receive root.
pub trait CompanionFileStorageBackend: Send + Sync + 'static {
    fn receive_dir(&self) -> io::Result<Option<PathBuf>>;

    fn exclusive_trim(&self) -> bool {
        false
    }

    fn open_trim<'a>(&'a self, _task: &'a str, _path: &'a Path) -> FileStorageCall<'a, File> {
        Box::pin(async { Err(io::ErrorKind::Unsupported.into()) })
    }

    /// Opt in only if flush verifies and syncs the live receiver.
    fn durable_flush(&self) -> bool {
        false
    }

    /// Resolved path and whether the user explicitly chose it.
    fn receive_folder(&self) -> io::Result<(Option<PathBuf>, bool)> {
        Ok((self.receive_dir()?, false))
    }

    /// `None` selects the interactive user's platform default.
    fn set_receive_dir<'a>(
        &'a self,
        path: Option<&'a Path>,
    ) -> FileStorageCall<'a, Option<PathBuf>>;

    /// Authorizes exactly the selected root and, for trees, its indexed manifest entry.
    fn open_approved_send<'a>(
        &'a self,
        share_id: &'a str,
        entry: u32,
        tree_entry: Option<u64>,
        path: &'a Path,
        offset: u64,
    ) -> FileStorageCall<'a, (u64, FileDataReader)>;

    fn describe_share_entry(
        &self,
        _share: &str,
        _entry: u32,
        _path: &Path,
        _start: u64,
    ) -> io::Result<(u64, Option<u64>, Vec<crate::file_transfer::TreeEntry>)> {
        Err(io::ErrorKind::Unsupported.into())
    }

    fn release_share_entry(&self, _share: &str, _entry: u32) -> bool {
        false
    }

    fn release_share(&self, _share: &str) {}

    fn bind_receive_directory(
        &self,
        _task: &str,
        _directory: &Path,
        _tree: Option<bool>,
    ) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    fn make_tree_directory<'a>(
        &'a self,
        _task: &'a str,
        _path: &'a Path,
    ) -> FileStorageCall<'a, ()> {
        Box::pin(async { Err(io::ErrorKind::Unsupported.into()) })
    }

    fn verify_tree_file<'a>(
        &'a self,
        _task: &'a str,
        _path: &'a Path,
        _size: u64,
        _digest: blake3::Hash,
        _cancel: &'a CancellationToken,
    ) -> FileStorageCall<'a, ()> {
        Box::pin(async { Err(io::ErrorKind::Unsupported.into()) })
    }

    fn publish_tree<'a>(
        &'a self,
        _task: &'a str,
        _name: &'a str,
        _cancel: &'a CancellationToken,
    ) -> FileStorageCall<'a, PathBuf> {
        Box::pin(async { Err(io::ErrorKind::Unsupported.into()) })
    }

    fn open_partial_read<'a>(
        &'a self,
        _task: &'a str,
        _path: &'a Path,
        _bytes: u64,
    ) -> FileStorageCall<'a, FileDataReader> {
        Box::pin(async { Err(io::ErrorKind::Unsupported.into()) })
    }

    fn checkpoint_receive<'a>(
        &'a self,
        _task: &'a str,
        _path: &'a Path,
        _offset: u64,
    ) -> FileStorageCall<'a, ()> {
        Box::pin(async { Err(io::ErrorKind::Unsupported.into()) })
    }

    fn trim_partial<'a>(
        &'a self,
        _task: &'a str,
        _path: &'a Path,
        _bytes: u64,
        _digest: blake3::Hash,
        _cancel: &'a CancellationToken,
    ) -> FileStorageCall<'a, ()> {
        Box::pin(async { Err(io::ErrorKind::Unsupported.into()) })
    }

    fn lookup_published<'a>(
        &'a self,
        _task: &'a str,
        _name: &'a str,
        _size: u64,
        _tree: bool,
    ) -> FileStorageCall<'a, Option<PathBuf>> {
        Box::pin(async { Err(io::ErrorKind::Unsupported.into()) })
    }

    fn open_saved<'a>(
        &'a self,
        _task: &'a str,
        _path: &'a Path,
        _receipt: &'a crate::file_transfer::FileReceipt,
    ) -> FileStorageCall<'a, (u64, FileDataReader)> {
        Box::pin(async { Err(io::ErrorKind::Unsupported.into()) })
    }

    fn open_receive<'a>(
        &'a self,
        task_id: &'a str,
        relative_path: &'a Path,
        expected_bytes: u64,
        offset: u64,
    ) -> FileStorageCall<'a, (u64, FileDataWriter)>;

    /// Verifies and atomically publishes the closed partial file without overwriting.
    fn finish_receive<'a>(
        &'a self,
        task_id: &'a str,
        relative_path: &'a Path,
        blake3_hex: Option<&'a str>,
    ) -> FileStorageCall<'a, PathBuf>;

    fn cleanup_partial<'a>(&'a self, task_id: &'a str) -> FileStorageCall<'a, ()>;

    /// Consumes approval created by the local UI, not by a service request.
    fn record_share(&self, _peer: &str, _paths: &[PathBuf]) -> io::Result<String> {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "share has no local approval",
        ))
    }
}

use crate::{
    file_transfer::{MAX_BASENAME, NameUnits},
    native_file_transfer::tree_fs,
};

use crate::file_transfer::is_windows_component as valid_component;

fn relative_components(path: &Path) -> io::Result<Vec<&str>> {
    let invalid_path = || invalid("expected a safe, non-empty relative file path");
    let raw = path.to_str().ok_or_else(invalid_path)?;
    // Inspect the spelling too: Path::components normalizes internal "." and
    // repeated separators, which must not create aliases for private paths.
    let parts: Vec<_> = if cfg!(windows) {
        raw.split(['/', '\\']).collect()
    } else {
        raw.split('/').collect()
    };
    if parts
        .iter()
        .any(|name| !valid_component(name) || name.eq_ignore_ascii_case(PARTIAL_DIR))
        || path
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(invalid_path());
    }
    Ok(parts)
}

fn task_component(task_id: &str) -> io::Result<String> {
    if task_id.is_empty() || task_id.len() > 120 || task_id.contains('\0') {
        return Err(invalid("invalid file task ID"));
    }
    if valid_component(task_id)
        && task_id.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
        })
    {
        return Ok(task_id.to_owned());
    }
    // Preserve common task IDs and encode everything else without collapsing
    // distinct IDs (including Windows case aliases) into the same directory.
    Ok(format!("~{}", hex::encode(task_id)))
}

fn absolute_parts(path: &Path) -> io::Result<(PathBuf, Vec<&str>)> {
    if !path.is_absolute() {
        return Err(invalid("companion filesystem paths must be absolute"));
    }
    let mut root = PathBuf::new();
    let mut names = Vec::new();
    for part in path.components() {
        match part {
            Component::Prefix(prefix) => {
                use std::path::Prefix;
                if !matches!(
                    prefix.kind(),
                    Prefix::Disk(_)
                        | Prefix::VerbatimDisk(_)
                        | Prefix::UNC(..)
                        | Prefix::VerbatimUNC(..)
                ) {
                    return Err(invalid("Windows device paths are not file destinations"));
                }
                root.push(part.as_os_str());
            }
            Component::RootDir => root.push(part.as_os_str()),
            Component::Normal(name) => {
                let name = name
                    .to_str()
                    .filter(|name| valid_component(name))
                    .ok_or_else(|| invalid("invalid absolute file path component"))?;
                names.push(name);
            }
            _ => return Err(invalid("relative component in absolute file path")),
        }
    }
    Ok((root, names))
}

fn normalized_absolute(path: &Path) -> io::Result<PathBuf> {
    let (root, names) = absolute_parts(path)?;
    Ok(root.join(names.iter().collect::<PathBuf>()))
}

fn open_absolute(path: &Path, directory: bool) -> io::Result<File> {
    let (root, names) = absolute_parts(path)?;
    let mut file = tree_fs::open_root(&root, false)?;
    let mut names = names.into_iter().peekable();
    while let Some(name) = names.next() {
        file = if !directory && names.peek().is_none() {
            storage_fs::open_entry(&file, name)?
        } else {
            storage_fs::directory(&file, name, false)?
        };
    }
    Ok(file)
}

const MAX_SHARE_RECORDS: usize = 4096;
const SHARE_APPROVAL_LIFETIME: Duration = Duration::from_secs(60);

struct SharedSource {
    path: PathBuf,
    version: tree_fs::FileVersion,
    tree: Option<CompanionShareTree>,
}

type ApprovalKey = (String, Vec<PathBuf>);

struct Approval {
    issued: std::time::Instant,
    cancelled: Arc<AtomicBool>,
    sources: Vec<Arc<SharedSource>>,
}

impl Approval {
    fn valid(&self) -> bool {
        !self.cancelled.load(Ordering::Acquire) && self.issued.elapsed() < SHARE_APPROVAL_LIFETIME
    }
}

#[derive(Default)]
struct SourcesState {
    approvals: HashMap<ApprovalKey, Approval>,
    submitted: HashMap<(String, u32), Arc<SharedSource>>,
}

#[derive(Default)]
struct ShareSources(Mutex<SourcesState>);

impl ShareSources {
    fn key(peer: &str, paths: &[PathBuf]) -> io::Result<ApprovalKey> {
        if peer.is_empty() || paths.is_empty() || paths.len() > MAX_SHARE_RECORDS {
            return Err(invalid("invalid local file share selection"));
        }
        let paths = paths
            .iter()
            .map(|path| normalized_absolute(path))
            .collect::<io::Result<_>>()?;
        Ok((peer.to_owned(), paths))
    }

    fn authorize(&self, peer: &str, paths: &[PathBuf]) -> io::Result<()> {
        self.authorize_cancellable(peer, paths, Arc::new(AtomicBool::new(false)))
    }

    fn authorize_cancellable(
        &self,
        peer: &str,
        paths: &[PathBuf],
        cancelled: Arc<AtomicBool>,
    ) -> io::Result<()> {
        let key = Self::key(peer, paths)?;
        let mut sources = Vec::with_capacity(key.1.len());
        for path in &key.1 {
            if cancelled.load(Ordering::Acquire) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let file = open_absolute(path, false)?;
            let metadata = file.metadata()?;
            tree_fs::check_object(&metadata)?;
            let version = tree_fs::FileVersion::from_handle(&file, &metadata)?;
            let tree = if metadata.is_dir() {
                Some(CompanionShareTree::scan_cancellable(
                    file, path, &cancelled,
                )?)
            } else {
                None
            };
            sources.push(Arc::new(SharedSource {
                path: path.clone(),
                version,
                tree,
            }));
        }
        let mut state = self.0.lock().unwrap();
        if cancelled.load(Ordering::Acquire) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        state.approvals.retain(|_, approval| approval.valid());
        if state.approvals.len() >= COLLAB_MAX_INFLIGHT_RPCS && !state.approvals.contains_key(&key)
        {
            return Err(io::Error::other(
                "too many pending local file share approvals",
            ));
        }
        state.approvals.insert(
            key,
            Approval {
                issued: std::time::Instant::now(),
                cancelled,
                sources,
            },
        );
        Ok(())
    }

    fn submit(&self, peer: &str, paths: &[PathBuf]) -> io::Result<String> {
        let key = Self::key(peer, paths)?;
        let mut state = self.0.lock().unwrap();
        let Approval { sources, .. } = state
            .approvals
            .remove(&key)
            .filter(Approval::valid)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "share has no local approval",
                )
            })?;
        if state.submitted.len() + sources.len() > MAX_SHARE_RECORDS {
            return Err(io::Error::other("too many submitted local file sources"));
        }
        let share_id = format!("{:032x}", rand::random::<u128>());
        for (index, source) in sources.into_iter().enumerate() {
            state
                .submitted
                .insert((share_id.clone(), index as u32), source);
        }
        Ok(share_id)
    }

    fn entry(&self, share: &str, index: u32) -> io::Result<Arc<SharedSource>> {
        self.0
            .lock()
            .unwrap()
            .submitted
            .get(&(share.to_owned(), index))
            .cloned()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "unknown approved share entry",
                )
            })
    }

    fn release_entry(&self, share: &str, entry: u32) -> bool {
        self.0
            .lock()
            .unwrap()
            .submitted
            .remove(&(share.to_owned(), entry))
            .is_some()
    }

    fn release(&self, share: &str) {
        self.0
            .lock()
            .unwrap()
            .submitted
            .retain(|(id, _), _| id != share);
    }
}

impl SharedSource {
    fn match_path(&self, path: &Path) -> io::Result<()> {
        if normalized_absolute(path)? != self.path {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "approved share path mismatch",
            ));
        }
        Ok(())
    }

    fn open_file(&self, path: &Path, offset: u64) -> io::Result<(u64, File)> {
        self.match_path(path)?;
        let mut file = open_absolute(&self.path, false)?;
        let metadata = file.metadata()?;
        if self.tree.is_some()
            || !metadata.is_file()
            || tree_fs::FileVersion::from_handle(&file, &metadata)? != self.version
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "submitted file selection changed",
            ));
        }
        if offset > metadata.len() {
            return Err(invalid("cannot read beyond end of source"));
        }
        file.seek(SeekFrom::Start(offset))?;
        Ok((metadata.len(), file))
    }
}

#[cfg(windows)]
fn windows_share_sources() -> &'static Arc<ShareSources> {
    static SOURCES: std::sync::OnceLock<Arc<ShareSources>> = std::sync::OnceLock::new();
    SOURCES.get_or_init(Arc::default)
}

#[cfg(windows)]
fn windows_file_storage(service_name: &str) -> io::Result<Arc<LocalFsFileStorageBackend>> {
    // Called only after verifying the current process is in a user session.
    // Keep task roots across reconnects; recover the folder choice from that
    // user's profile on process restart.
    static STORAGE: std::sync::OnceLock<Mutex<HashMap<String, Arc<LocalFsFileStorageBackend>>>> =
        std::sync::OnceLock::new();
    let service_name = service_name.to_ascii_lowercase();
    let mut storages = STORAGE.get_or_init(Mutex::default).lock().unwrap();
    if let Some(storage) = storages.get(&service_name) {
        return Ok(storage.clone());
    }
    let profile = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "LOCALAPPDATA is unavailable"))?;
    let preference = profile
        .join("MioCube")
        .join(format!("receive-dir-{service_name}.json"));
    let mut storage = LocalFsFileStorageBackend::with_receive_preference(preference)
        .inspect_err(|error| warn_storage_error("load_receive_folder", error))?;
    storage.sources = windows_share_sources().clone();
    let storage = Arc::new(storage);
    storages.insert(service_name, storage.clone());
    Ok(storage)
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct FileKey(u64, u64);

#[derive(Clone, Copy)]
struct PartialPlan {
    bytes: u64,
    key: FileKey,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct PublicationIntent {
    original_name: String,
    candidate: String,
    key: FileKey,
    tree: bool,
}

const PUBLICATION_INTENT: &str = ".publication.json";

fn read_publication_intent(anchor: &File, task: &str) -> io::Result<Option<PublicationIntent>> {
    let open = || {
        let staging = walk_dirs(anchor, &[PARTIAL_DIR, task], false)?;
        storage_fs::open_entry(&staging, PUBLICATION_INTENT)
    };
    let file = match open() {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    storage_fs::partial_key(&file)?;
    // A torn intent predates rename: publication only begins after its fsync.
    Ok(serde_json::from_reader(file.take(8 * 1024)).ok())
}

fn write_publication_intent(task: &File, intent: &PublicationIntent) -> io::Result<()> {
    let mut file = storage_fs::partial(task, PUBLICATION_INTENT, true)?;
    storage_fs::partial_key(&file)?;
    file.set_len(0)?;
    serde_json::to_writer(&mut file, intent)?;
    file.sync_all()?;
    #[cfg(unix)]
    task.sync_all()?;
    Ok(())
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum TreeObject {
    Directory(FileKey),
    File(tree_fs::FileVersion),
}

struct PartialTask {
    root: PathBuf,
    tree: bool,
    tree_objects: Arc<HashMap<PathBuf, TreeObject>>,
    files: HashMap<PathBuf, PartialPlan>,
}

/// Production backend; always run as the interactive user.
pub struct LocalFsFileStorageBackend {
    receive_dir: Arc<Mutex<ReceiveDirectoryState>>,
    receive_preference: Option<PathBuf>,
    #[cfg(test)]
    pause_receive_dir: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    #[cfg(test)]
    pause_finish: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    #[cfg(test)]
    pub(super) wait_for_source: Option<CancellationToken>,
    #[cfg(test)]
    pause_flush: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    partials: Mutex<HashMap<String, PartialTask>>,
    sources: Arc<ShareSources>,
}

impl LocalFsFileStorageBackend {
    pub fn new(receive_dir: Option<PathBuf>) -> Self {
        let chosen = receive_dir.is_some();
        Self {
            receive_dir: Arc::new(Mutex::new(ReceiveDirectoryState {
                path: receive_dir.or_else(|| {
                    crate::native_files::FileReceiveFolder::SystemDownloads
                        .directory()
                        .ok()
                }),
                chosen,
            })),
            receive_preference: None,
            #[cfg(test)]
            pause_receive_dir: None,
            #[cfg(test)]
            pause_finish: None,
            #[cfg(test)]
            wait_for_source: None,
            #[cfg(test)]
            pause_flush: None,
            partials: Mutex::default(),
            sources: Arc::default(),
        }
    }

    #[cfg(any(windows, test))]
    fn with_receive_preference(preference: PathBuf) -> io::Result<Self> {
        let chosen = match std::fs::read(&preference) {
            Ok(bytes) => match serde_json::from_slice(&bytes)? {
                FileReceiveFolderDto::SystemDownloads => None,
                FileReceiveFolderDto::ChosenDirectory { path } => Some(normalized_absolute(&path)?),
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let mut storage = Self::new(chosen);
        storage.receive_preference = Some(preference);
        Ok(storage)
    }

    /// The caller is the interactive user-side selection flow, never a service RPC.
    pub fn authorize_share_paths(&self, peer: &str, paths: &[PathBuf]) -> io::Result<()> {
        self.sources.authorize(peer, paths)
    }

    fn is_tree(&self, task: &str) -> bool {
        self.partials
            .lock()
            .unwrap()
            .get(task)
            .is_some_and(|task| task.tree)
    }

    fn task_root(&self, task_id: &str) -> io::Result<PathBuf> {
        if let Some(task) = self.partials.lock().unwrap().get(task_id) {
            return Ok(task.root.clone());
        }
        self.receive_dir()?.ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "no receive directory configured")
        })
    }
}

impl CompanionFileStorageBackend for LocalFsFileStorageBackend {
    fn exclusive_trim(&self) -> bool {
        cfg!(windows)
    }

    fn open_trim<'a>(&'a self, task: &'a str, path: &'a Path) -> FileStorageCall<'a, File> {
        Box::pin(async move {
            let root = self.task_root(task)?;
            let tree = self.is_tree(task);
            let task = task_component(task)?;
            let path = path.to_owned();
            filesystem(move || {
                let root = open_absolute(&root, true)?;
                let (parent, name) = partial_parent(&root, &task, &path, false, tree)?;
                // Windows partial() excludes other writers and DELETE opens.
                let file = storage_fs::partial(&parent, &name, false)?;
                storage_fs::partial_key(&file)?;
                Ok(file)
            })
            .await
        })
    }

    fn durable_flush(&self) -> bool {
        true
    }

    fn receive_dir(&self) -> io::Result<Option<PathBuf>> {
        Ok(self.receive_dir.lock().unwrap().path.clone())
    }

    fn receive_folder(&self) -> io::Result<(Option<PathBuf>, bool)> {
        let state = self.receive_dir.lock().unwrap();
        Ok((state.path.clone(), state.chosen))
    }

    fn set_receive_dir<'a>(
        &'a self,
        path: Option<&'a Path>,
    ) -> FileStorageCall<'a, Option<PathBuf>> {
        Box::pin(async move {
            #[cfg(test)]
            if let Some((entered, resume)) = &self.pause_receive_dir {
                entered.notify_one();
                resume.notified().await;
            }
            let path = path.map(Path::to_owned);
            let state = self.receive_dir.clone();
            let preference = self.receive_preference.clone();
            filesystem(move || {
                let chosen = path.is_some();
                let path = match path {
                    Some(path) => path,
                    None => crate::native_files::FileReceiveFolder::SystemDownloads.directory()?,
                };
                let path = normalized_absolute(&path)?;
                open_absolute(&path, true)?;
                let mut state = state.lock().unwrap();
                let next = ReceiveDirectoryState {
                    path: Some(path.clone()),
                    chosen,
                };
                if let Some(preference) = preference {
                    let (folder, _) = next.clone().folder().expect("resolved receive directory");
                    std::fs::create_dir_all(preference.parent().expect("profile directory"))?;
                    crate::native_files::write_private_atomic(
                        &preference,
                        &serde_json::to_vec(&folder)?,
                    )?;
                }
                *state = next;
                Ok(Some(path))
            })
            .await
        })
    }

    fn open_approved_send<'a>(
        &'a self,
        share: &'a str,
        entry: u32,
        tree_entry: Option<u64>,
        path: &'a Path,
        offset: u64,
    ) -> FileStorageCall<'a, (u64, FileDataReader)> {
        Box::pin(async move {
            let source = self.sources.entry(share, entry)?;
            #[cfg(test)]
            if let Some(release) = &self.wait_for_source {
                release.cancelled().await;
            }
            if let Some(tree_entry) = tree_entry {
                relative_components(path)?;
                let tree = source
                    .tree
                    .as_ref()
                    .ok_or_else(|| invalid("share is not a directory"))?;
                let (len, reader) = tree.open(tree_entry, path, offset).await?;
                // SendBody has the same owned reader contract as Conn #4.
                Ok((len, reader))
            } else {
                let path = path.to_owned();
                let (len, file) = filesystem(move || source.open_file(&path, offset)).await?;
                Ok((
                    len,
                    Box::new(tokio::fs::File::from_std(file)) as FileDataReader,
                ))
            }
        })
    }

    fn describe_share_entry(
        &self,
        share: &str,
        entry: u32,
        path: &Path,
        start: u64,
    ) -> io::Result<(u64, Option<u64>, Vec<crate::file_transfer::TreeEntry>)> {
        let source = self.sources.entry(share, entry)?;
        source.match_path(path)?;
        if let Some(tree) = &source.tree {
            let (size, count) = tree.describe();
            if start > count {
                return Err(invalid("manifest position exceeds entry count"));
            }
            // Bound JSON to the local control frame limit even for long names.
            Ok((size, Some(count), tree.manifest_page(start as usize, 128)))
        } else if start == 0 {
            let (size, _) = source.open_file(path, 0)?;
            Ok((size, None, Vec::new()))
        } else {
            Err(invalid("regular files have no manifest"))
        }
    }

    fn release_share_entry(&self, share: &str, entry: u32) -> bool {
        self.sources.release_entry(share, entry)
    }

    fn release_share(&self, share: &str) {
        self.sources.release(share);
    }

    fn bind_receive_directory(
        &self,
        task: &str,
        directory: &Path,
        tree: Option<bool>,
    ) -> io::Result<()> {
        task_component(task)?;
        let directory = normalized_absolute(directory)?;
        let mut partials = self.partials.lock().unwrap();
        let entry = partials
            .entry(task.to_owned())
            .or_insert_with(|| PartialTask {
                root: directory.clone(),
                tree: tree.unwrap_or(false),
                tree_objects: Default::default(),
                files: HashMap::new(),
            });
        if entry.root != directory || tree.is_some_and(|tree| tree != entry.tree) {
            return Err(integrity("receive directory changed for this task"));
        }
        Ok(())
    }

    fn make_tree_directory<'a>(&'a self, task: &'a str, path: &'a Path) -> FileStorageCall<'a, ()> {
        Box::pin(async move {
            let root = self.task_root(task)?;
            let task_dir = task_component(task)?;
            let path: PathBuf = relative_components(path)?.into_iter().collect();
            let relative = path.clone();
            let key = filesystem(move || {
                let anchor = open_absolute(&root, true)?;
                let tree = walk_dirs(&anchor, &[PARTIAL_DIR, &task_dir, "tree"], true)?;
                let parts = relative_components(&relative)?;
                let _opened = walk_dirs(&tree, &parts, true)?;
                #[cfg(unix)]
                _opened.sync_all()?;
                storage_fs::key(&_opened)
            })
            .await?;
            let mut partials = self.partials.lock().unwrap();
            let task = partials
                .get_mut(task)
                .filter(|task| task.tree)
                .ok_or_else(|| invalid("unknown receive tree"))?;
            Arc::make_mut(&mut task.tree_objects).insert(path, TreeObject::Directory(key));
            Ok(())
        })
    }

    fn verify_tree_file<'a>(
        &'a self,
        task: &'a str,
        path: &'a Path,
        size: u64,
        digest: blake3::Hash,
        cancel: &'a CancellationToken,
    ) -> FileStorageCall<'a, ()> {
        Box::pin(async move {
            let root = self.task_root(task)?;
            let task_dir = task_component(task)?;
            let path: PathBuf = relative_components(path)?.into_iter().collect();
            let relative = path.clone();
            let cancel = cancel.child_token();
            let _cancel_on_drop = cancel.clone().drop_guard();
            let version = filesystem(move || {
                let anchor = open_absolute(&root, true)?;
                let (parent, name) = partial_parent(&anchor, &task_dir, &relative, false, true)?;
                let mut file = storage_fs::partial(&parent, &name, false)?;
                storage_fs::partial_key(&file)?;
                let version = tree_fs::FileVersion::from_handle(&file, &file.metadata()?)?;
                if version.size != size {
                    return Err(integrity("staged tree file length does not match"));
                }
                verify_file_blake3(&mut file, digest, &cancel)?;
                if tree_fs::FileVersion::from_handle(&file, &file.metadata()?)? != version {
                    return Err(integrity("staged tree file changed during verification"));
                }
                file.sync_all()?;
                Ok(version)
            })
            .await?;
            let mut partials = self.partials.lock().unwrap();
            let task = partials
                .get_mut(task)
                .filter(|task| task.tree)
                .ok_or_else(|| invalid("unknown receive tree"))?;
            Arc::make_mut(&mut task.tree_objects).insert(path, TreeObject::File(version));
            Ok(())
        })
    }

    fn publish_tree<'a>(
        &'a self,
        task: &'a str,
        name: &'a str,
        cancel: &'a CancellationToken,
    ) -> FileStorageCall<'a, PathBuf> {
        Box::pin(async move {
            if !valid_component(name) {
                return Err(invalid("invalid receive tree name"));
            }
            let (root, objects) = {
                let partials = self.partials.lock().unwrap();
                let partial = partials
                    .get(task)
                    .filter(|task| task.tree)
                    .ok_or_else(|| invalid("unknown receive tree"))?;
                (partial.root.clone(), partial.tree_objects.clone())
            };
            let task_dir = task_component(task)?;
            let name = name.to_owned();
            let cancel = cancel.child_token();
            let _cancel_on_drop = cancel.clone().drop_guard();
            let saved = filesystem(move || {
                let anchor = open_absolute(&root, true)?;
                let parent = walk_dirs(&anchor, &[PARTIAL_DIR, &task_dir], true)?;
                let tree = storage_fs::directory(&parent, "tree", true)?;
                let key = storage_fs::key(&tree)?;
                verify_tree_inventory(&tree, &objects, &cancel)?;
                // NTFS needs the verification handle closed before the DELETE open.
                drop(tree);
                let saved = publish_at_first_free_name(
                    Some(&anchor),
                    &name,
                    &cancel,
                    |candidate| storage_fs::destination_exists(&anchor, candidate),
                    |candidate| {
                        write_publication_intent(
                            &parent,
                            &PublicationIntent {
                                original_name: name.clone(),
                                candidate: candidate.to_owned(),
                                key,
                                tree: true,
                            },
                        )
                    },
                    |candidate| {
                        storage_fs::publish_directory(&parent, "tree", &anchor, candidate, key)
                    },
                )?;
                Ok(root.join(saved))
            })
            .await?;
            // Only the small durable intent is needed to recover a lost reply.
            self.partials.lock().unwrap().remove(task);
            Ok(saved)
        })
    }

    fn open_partial_read<'a>(
        &'a self,
        task: &'a str,
        path: &'a Path,
        bytes: u64,
    ) -> FileStorageCall<'a, FileDataReader> {
        Box::pin(async move {
            let task_dir = task_component(task)?;
            let root = self.task_root(task)?;
            let tree = self.is_tree(task);
            let path = path.to_owned();
            let file = filesystem(move || {
                let root = open_absolute(&root, true)?;
                let (parent, name) = partial_parent(&root, &task_dir, &path, false, tree)?;
                let file = storage_fs::open_entry(&parent, &name)?;
                storage_fs::partial_key(&file)?;
                if file.metadata()?.len() < bytes {
                    return Err(integrity("checkpoint exceeds durable staging length"));
                }
                Ok(file)
            })
            .await?;
            Ok(Box::new(tokio::fs::File::from_std(file)) as FileDataReader)
        })
    }

    fn checkpoint_receive<'a>(
        &'a self,
        task: &'a str,
        path: &'a Path,
        offset: u64,
    ) -> FileStorageCall<'a, ()> {
        Box::pin(async move {
            let root = self.task_root(task)?;
            let tree = self.is_tree(task);
            let task = task_component(task)?;
            let path = path.to_owned();
            filesystem(move || {
                let root = open_absolute(&root, true)?;
                let (parent, name) = partial_parent(&root, &task, &path, false, tree)?;
                let file = storage_fs::partial(&parent, &name, false)?;
                storage_fs::partial_key(&file)?;
                if file.metadata()?.len() != offset {
                    return Err(integrity("receive checkpoint did not reach disk"));
                }
                file.sync_all()?;
                #[cfg(unix)]
                parent.sync_all()?;
                Ok(())
            })
            .await
        })
    }

    fn trim_partial<'a>(
        &'a self,
        task: &'a str,
        path: &'a Path,
        bytes: u64,
        digest: blake3::Hash,
        cancel: &'a CancellationToken,
    ) -> FileStorageCall<'a, ()> {
        Box::pin(async move {
            let root = self.task_root(task)?;
            let tree = self.is_tree(task);
            let task = task_component(task)?;
            let path = path.to_owned();
            let cancel = cancel.child_token();
            let _cancel_on_drop = cancel.clone().drop_guard();
            filesystem(move || {
                let root = open_absolute(&root, true)?;
                let (parent, name) = partial_parent(&root, &task, &path, false, tree)?;
                let mut file = storage_fs::partial(&parent, &name, false)?;
                storage_fs::partial_key(&file)?;
                if file.metadata()?.len() < bytes {
                    return Err(integrity("durable staging length changed"));
                }
                verify_file_blake3(&mut (&mut file).take(bytes), digest, &cancel)?;
                file.set_len(bytes)?;
                file.sync_all()
            })
            .await
        })
    }

    fn lookup_published<'a>(
        &'a self,
        task: &'a str,
        name: &'a str,
        size: u64,
        tree: bool,
    ) -> FileStorageCall<'a, Option<PathBuf>> {
        Box::pin(async move {
            let root = self.task_root(task)?;
            let id = task;
            let task = task_component(task)?;
            let name = name.to_owned();
            let found = filesystem(move || {
                let anchor = open_absolute(&root, true)?;
                let Some(intent) = read_publication_intent(&anchor, &task)? else {
                    return Ok(None);
                };
                if intent.original_name != name
                    || intent.tree != tree
                    || !valid_component(&intent.candidate)
                {
                    return Err(integrity(
                        "publication intent does not match the receive task",
                    ));
                }
                match storage_fs::open_entry(&anchor, &intent.candidate) {
                    Ok(file) => {
                        let metadata = file.metadata()?;
                        if storage_fs::key(&file)? == intent.key
                            && if tree {
                                metadata.is_dir()
                            } else {
                                metadata.is_file() && metadata.len() == size
                            }
                        {
                            Ok(Some(root.join(intent.candidate)))
                        } else {
                            Ok(None)
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                    Err(error) => Err(error),
                }
            })
            .await?;
            if found.is_some() {
                self.partials.lock().unwrap().remove(id);
            }
            Ok(found)
        })
    }

    fn open_saved<'a>(
        &'a self,
        task: &'a str,
        path: &'a Path,
        receipt: &'a crate::file_transfer::FileReceipt,
    ) -> FileStorageCall<'a, (u64, FileDataReader)> {
        Box::pin(async move {
            task_component(task)?;
            if task != receipt.id
                || !valid_component(&receipt.saved_name)
                || path.file_name().and_then(|name| name.to_str())
                    != Some(receipt.saved_name.as_str())
            {
                return Err(integrity("saved file does not match receive receipt"));
            }
            let path = path.to_owned();
            let task = task_component(task)?;
            let name = receipt.saved_name.clone();
            let size = receipt.size;
            let file = filesystem(move || {
                let root = path
                    .parent()
                    .ok_or_else(|| invalid("saved file has no receive root"))?;
                let anchor = open_absolute(root, true)?;
                let intent = read_publication_intent(&anchor, &task)?
                    .filter(|intent| !intent.tree && intent.candidate == name)
                    .ok_or_else(|| {
                        io::Error::new(io::ErrorKind::NotFound, "unknown completed receive")
                    })?;
                let file = storage_fs::open_entry(&anchor, &name)?;
                let meta = file.metadata()?;
                if !meta.is_file() || meta.len() != size || storage_fs::key(&file)? != intent.key {
                    return Err(integrity("saved file identity or length changed"));
                }
                Ok(file)
            })
            .await?;
            Ok((
                size,
                Box::new(tokio::fs::File::from_std(file)) as FileDataReader,
            ))
        })
    }

    fn open_receive<'a>(
        &'a self,
        task_id: &'a str,
        relative_path: &'a Path,
        expected_bytes: u64,
        offset: u64,
    ) -> FileStorageCall<'a, (u64, FileDataWriter)> {
        Box::pin(async move {
            if offset > expected_bytes {
                return Err(invalid("resume offset exceeds expected file length"));
            }
            let task = task_component(task_id)?;
            let root = self.task_root(task_id)?;
            let tree = self.is_tree(task_id);
            // Normalize admission keys across Windows slash spellings.
            let relative_path = relative_components(relative_path)?
                .iter()
                .collect::<PathBuf>();
            let previous = self
                .partials
                .lock()
                .unwrap()
                .get(task_id)
                .and_then(|task| task.files.get(&relative_path))
                .copied();
            if previous.is_some_and(|plan| plan.bytes != expected_bytes) {
                return Err(invalid("resume expected length changed"));
            }
            let (file, sync, key) = filesystem({
                let (root, relative) = (root.clone(), relative_path.clone());
                move || {
                    let root = open_absolute(&root, true)?;
                    if !tree {
                        check_destination(&root, &relative)?;
                    }
                    let (parent, name) =
                        partial_parent(&root, &task, &relative, offset == 0, tree)?;
                    let mut file = storage_fs::partial(&parent, &name, offset == 0)?;
                    let key = storage_fs::partial_key(&file)?;
                    if previous.is_some_and(|plan| plan.key != key) {
                        return Err(invalid("partial file was replaced"));
                    }
                    if file.metadata()?.len() != offset {
                        return Err(invalid("partial file length does not match resume offset"));
                    }
                    if offset != 0 {
                        file.sync_all()?;
                    }
                    file.seek(SeekFrom::Start(offset))?;
                    let sync = Arc::new(file.try_clone()?);
                    #[cfg(unix)]
                    if offset == 0 {
                        parent.sync_all()?;
                    }
                    Ok((file, sync, key))
                }
            })
            .await?;
            self.partials
                .lock()
                .unwrap()
                .entry(task_id.to_owned())
                .or_insert_with(|| PartialTask {
                    root,
                    tree: false,
                    tree_objects: Default::default(),
                    files: HashMap::new(),
                })
                .files
                .insert(
                    relative_path,
                    PartialPlan {
                        bytes: expected_bytes,
                        key,
                    },
                );
            let writer: FileDataWriter = Box::new(DurableFile {
                #[cfg(test)]
                pause: self.pause_flush.clone().filter(|_| task_id == "large").map(
                    |(entered, resume)| {
                        Box::pin(async move {
                            entered.notify_one();
                            resume.notified().await;
                        }) as Pin<Box<dyn Future<Output = ()> + Send>>
                    },
                ),
                file: tokio::fs::File::from_std(file),
                sync,
                syncing: None,
                offset,
                dirty: true,
                closed: false,
            });
            Ok((offset, writer))
        })
    }

    fn finish_receive<'a>(
        &'a self,
        task_id: &'a str,
        relative_path: &'a Path,
        blake3_hex: Option<&'a str>,
    ) -> FileStorageCall<'a, PathBuf> {
        Box::pin(async move {
            let task = task_component(task_id)?;
            let relative = relative_components(relative_path)?
                .iter()
                .collect::<PathBuf>();
            let digest = required_blake3(blake3_hex)?;
            let (root, plan) = {
                let partials = self.partials.lock().unwrap();
                let partial = partials
                    .get(task_id)
                    .ok_or_else(|| invalid("unknown partial task"))?;
                let plan = partial
                    .files
                    .get(&relative)
                    .ok_or_else(|| invalid("unknown partial file"))?;
                (partial.root.clone(), *plan)
            };
            #[cfg(test)]
            if task_id == "large"
                && let Some((entered, resume)) = &self.pause_finish
            {
                entered.notify_one();
                resume.notified().await;
            }
            let cancel = CancellationToken::new();
            let _cancel_on_drop = cancel.clone().drop_guard();
            let saved = filesystem({
                let relative = relative.clone();
                move || publish_partial(&root, &task, &relative, plan, digest, &cancel)
            })
            .await?;
            let mut partials = self.partials.lock().unwrap();
            if let Some(task) = partials.get_mut(task_id) {
                task.files.remove(&relative);
                if task.files.is_empty() && !task.tree {
                    partials.remove(task_id);
                }
            }
            Ok(saved)
        })
    }

    fn cleanup_partial<'a>(&'a self, task_id: &'a str) -> FileStorageCall<'a, ()> {
        Box::pin(async move {
            let task = task_component(task_id)?;
            let root = self.task_root(task_id)?;
            let registered = self
                .partials
                .lock()
                .unwrap()
                .get(task_id)
                .filter(|partial| partial.tree)
                .map(|partial| (partial.tree_objects.clone(), partial.files.clone()));
            filesystem(move || {
                let root = open_absolute(&root, true)?;
                match storage_fs::directory(&root, PARTIAL_DIR, false) {
                    Ok(partial) => {
                        // A failed publish must not turn a foreign entry into
                        // an owned partial. Include unfinished, pinned writers
                        // only for cleanup, never in the publication inventory.
                        match walk_dirs(&partial, &[&task, "tree"], false) {
                            Ok(tree) => {
                                let (mut verified, unfinished) = registered
                                    .ok_or_else(|| integrity("no inventory for staged tree"))?;
                                for (path, plan) in unfinished {
                                    if verified.contains_key(&path) {
                                        continue;
                                    }
                                    let parts = relative_components(&path)?;
                                    let (name, dirs) = parts.split_last().unwrap();
                                    let parent = walk_dirs(&tree, dirs, false)?;
                                    let file = storage_fs::open_entry(&parent, name)?;
                                    if storage_fs::partial_key(&file)? != plan.key {
                                        return Err(integrity("staged file was replaced"));
                                    }
                                    let version = tree_fs::FileVersion::from_handle(
                                        &file,
                                        &file.metadata()?,
                                    )?;
                                    Arc::make_mut(&mut verified)
                                        .insert(path, TreeObject::File(version));
                                }
                                verify_tree_inventory(&tree, &verified, &CancellationToken::new())?;
                            }
                            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                            Err(error) => return Err(error),
                        }
                        storage_fs::cleanup(&partial, &task)
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                    Err(error) => Err(error),
                }
            })
            .await?;
            self.partials.lock().unwrap().remove(task_id);
            Ok(())
        })
    }

    fn record_share(&self, peer: &str, paths: &[PathBuf]) -> io::Result<String> {
        self.sources.submit(peer, paths)
    }
}

async fn filesystem<T: Send + 'static>(
    operation: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(io::Error::other)?
}

struct DurableFile {
    #[cfg(test)]
    pause: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
    file: tokio::fs::File,
    sync: Arc<File>,
    syncing: Option<tokio::task::JoinHandle<io::Result<()>>>,
    offset: u64,
    dirty: bool,
    closed: bool,
}

impl AsyncWrite for DurableFile {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        let result = ready!(Pin::new(&mut this.file).poll_write(cx, bytes))?;
        this.offset += result as u64;
        this.dirty = true;
        Poll::Ready(Ok(result))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.closed || !self.dirty {
            return Poll::Ready(Ok(()));
        }
        if self.syncing.is_none() {
            ready!(Pin::new(&mut self.file).poll_flush(cx))?;
            #[cfg(test)]
            if let Some(pause) = &mut self.pause {
                ready!(pause.as_mut().poll(cx));
                self.pause = None;
            }
            let sync = self.sync.clone();
            let offset = self.offset;
            self.syncing = Some(tokio::task::spawn_blocking(move || {
                if sync.metadata()?.len() != offset {
                    return Err(integrity("receive checkpoint did not reach disk"));
                }
                sync.sync_all()
            }));
        }
        let result =
            ready!(Pin::new(self.syncing.as_mut().unwrap()).poll(cx)).map_err(io::Error::other)?;
        self.syncing = None;
        self.dirty = result.is_err();
        Poll::Ready(result)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        ready!(self.as_mut().poll_flush(cx))?;
        self.closed = true;
        Poll::Ready(Ok(()))
    }
}

fn walk_dirs(root: &File, dirs: &[&str], create: bool) -> io::Result<File> {
    let mut parent = root.try_clone()?;
    for name in dirs {
        parent = storage_fs::directory(&parent, name, create)?;
    }
    Ok(parent)
}

fn check_destination(root: &File, relative: &Path) -> io::Result<()> {
    let parts = relative_components(relative)?;
    let (name, dirs) = parts.split_last().unwrap();
    let entry = destination_parent(root, dirs, false)
        .and_then(|parent| storage_fs::destination_exists(&parent, name));
    match entry {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn destination_parent(root: &File, dirs: &[&str], create: bool) -> io::Result<File> {
    let Some((head, tail)) = dirs.split_first() else {
        return root.try_clone();
    };
    let first = storage_fs::directory(root, head, create)?;
    // Windows can resolve an 8.3 alias without spelling the reserved name.
    // Compare the opened directory objects rather than their names.
    match storage_fs::directory(root, PARTIAL_DIR, false) {
        Ok(partials) if storage_fs::key(&first)? == storage_fs::key(&partials)? => {
            return Err(invalid("destination is inside the partial store"));
        }
        Ok(_) => (),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error),
    }
    walk_dirs(&first, tail, create)
}

fn partial_parent(
    root: &File,
    task: &str,
    relative: &Path,
    create: bool,
    tree: bool,
) -> io::Result<(File, String)> {
    let parts = relative_components(relative)?;
    let (name, dirs) = parts.split_last().unwrap();
    let partial = walk_dirs(root, &[PARTIAL_DIR, task], create)?;
    if tree {
        let tree = storage_fs::directory(&partial, "tree", create)?;
        Ok((walk_dirs(&tree, dirs, false)?, (*name).to_owned()))
    } else {
        let parent = walk_dirs(&partial, dirs, create)?;
        let staging = format!(".file-{}.partial", blake3::hash(name.as_bytes()).to_hex());
        // Keep pre-upgrade paused receives resumable. A new task never appends
        // an extension to its offered basename.
        let legacy = format!("{name}.part");
        let units = if cfg!(windows) {
            NameUnits::Utf16
        } else {
            NameUnits::Bytes
        };
        if units.len(&legacy) <= MAX_BASENAME
            && storage_fs::destination_exists(&parent, &legacy)?
            && !storage_fs::destination_exists(&parent, &staging)?
        {
            return Ok((parent, legacy));
        }
        Ok((parent, staging))
    }
}

fn integrity(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn required_blake3(digest: Option<&str>) -> io::Result<blake3::Hash> {
    digest
        .and_then(|hex| blake3::Hash::from_hex(hex).ok())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "a valid BLAKE3 digest is required",
            )
        })
}

fn verify_file_blake3(
    file: &mut impl Read,
    digest: blake3::Hash,
    cancel: &CancellationToken,
) -> io::Result<()> {
    let mut hash = blake3::Hasher::new();
    let mut buffer = vec![0; COLLAB_CHUNK_MAX_PAYLOAD];
    loop {
        if cancel.is_cancelled() {
            return Err(stream_closed());
        }
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
    }
    if hash.finalize() != digest {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "BLAKE3 digest mismatch",
        ));
    }
    Ok(())
}

fn verify_tree_inventory(
    root: &File,
    objects: &HashMap<PathBuf, TreeObject>,
    cancel: &CancellationToken,
) -> io::Result<()> {
    let mismatch = |_| integrity("staged tree differs from verified inventory");
    let mut inventory = crate::file_transfer::TreeInventory::new(
        objects.iter().map(|(path, object)| (path.clone(), *object)),
    )
    .map_err(mismatch)?;
    let mut directories = vec![(PathBuf::new(), root.try_clone()?)];
    while let Some((path, directory)) = directories.pop() {
        for name in tree_fs::names(&directory)? {
            if cancel.is_cancelled() {
                return Err(stream_closed());
            }
            let path = path.join(&name);
            let entry = storage_fs::open_entry(&directory, &name)?;
            let metadata = entry.metadata()?;
            if metadata.is_dir() {
                inventory
                    .observe(&path, &TreeObject::Directory(storage_fs::key(&entry)?))
                    .map_err(mismatch)?;
                directories.push((path, entry));
            } else if metadata.is_file() {
                storage_fs::partial_key(&entry)?;
                let version = tree_fs::FileVersion::from_handle(&entry, &metadata)?;
                inventory
                    .observe(&path, &TreeObject::File(version))
                    .map_err(mismatch)?;
            } else {
                return Err(integrity("unexpected staged entry type"));
            }
        }
    }
    inventory.finish().map_err(mismatch)
}

fn publish_partial(
    root: &Path,
    task: &str,
    relative: &Path,
    plan: PartialPlan,
    digest: blake3::Hash,
    cancel: &CancellationToken,
) -> io::Result<PathBuf> {
    let anchor = open_absolute(root, true)?;
    let (source, part) = partial_parent(&anchor, task, relative, false, false)?;
    let mut file = storage_fs::for_publish(&source, &part)?;
    if storage_fs::partial_key(&file)? != plan.key || file.metadata()?.len() != plan.bytes {
        return Err(invalid(
            "partial file changed or does not match the expected size",
        ));
    }
    let version = tree_fs::FileVersion::from_handle(&file, &file.metadata()?)?;
    verify_file_blake3(&mut file, digest, cancel)?;
    if tree_fs::FileVersion::from_handle(&file, &file.metadata()?)? != version {
        return Err(integrity("staged file changed during verification"));
    }
    file.sync_all()?;
    if cancel.is_cancelled() {
        return Err(stream_closed());
    }

    let parts = relative_components(relative)?;
    let (name, dirs) = parts.split_last().unwrap();
    let parent = destination_parent(&anchor, dirs, true)?;
    let staging = walk_dirs(&anchor, &[PARTIAL_DIR, task], false)?;
    let saved = publish_at_first_free_name(
        Some(&parent),
        name,
        cancel,
        |candidate| storage_fs::destination_exists(&parent, candidate),
        |candidate| {
            // Only managed, single-basename receives use the peer receipt journal.
            if dirs.is_empty() {
                write_publication_intent(
                    &staging,
                    &PublicationIntent {
                        original_name: (*name).to_owned(),
                        candidate: candidate.to_owned(),
                        key: plan.key,
                        tree: false,
                    },
                )?;
            }
            Ok(())
        },
        |candidate| storage_fs::publish(&source, &part, &file, &parent, candidate),
    )?;
    Ok(root.join(relative).with_file_name(saved))
}

fn publish_at_first_free_name(
    directory: Option<&File>,
    name: &str,
    cancel: &CancellationToken,
    mut exists: impl FnMut(&str) -> io::Result<bool>,
    mut record_intent: impl FnMut(&str) -> io::Result<()>,
    mut publish: impl FnMut(&str) -> io::Result<()>,
) -> io::Result<String> {
    let units = if cfg!(windows) {
        NameUnits::Utf16
    } else {
        NameUnits::Bytes
    };
    for candidate in
        crate::native_file_transfer::publication_names(name, MAX_BASENAME, units, || {
            directory.ok_or_else(stream_closed)?.try_clone()
        })
    {
        if cancel.is_cancelled() {
            return Err(stream_closed());
        }
        if exists(&candidate)? {
            continue;
        }
        if cancel.is_cancelled() {
            return Err(stream_closed());
        }
        record_intent(&candidate)?;
        match publish(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate a unique saved file name",
    ))
}

#[cfg(unix)]
mod storage_fs {
    use super::*;
    use rustix::fs::{self, AtFlags, Mode, OFlags};

    pub(super) fn open_entry(parent: &File, name: &str) -> io::Result<File> {
        let file = tree_fs::open_child(parent, name)?;
        tree_fs::check_object(&file.metadata()?)?;
        Ok(file)
    }

    pub(super) fn directory(parent: &File, name: &str, create: bool) -> io::Result<File> {
        if create {
            match fs::mkdirat(parent, name, Mode::RWXU) {
                Ok(()) | Err(rustix::io::Errno::EXIST) => (),
                Err(error) => return Err(error.into()),
            }
        }
        Ok(fs::openat(
            parent,
            name,
            OFlags::DIRECTORY | OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?
        .into())
    }

    pub(super) fn partial(parent: &File, name: &str, create: bool) -> io::Result<File> {
        let mut flags = OFlags::RDWR | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        if create {
            flags |= OFlags::CREATE;
        }
        Ok(fs::openat(parent, name, flags, Mode::RUSR | Mode::WUSR)?.into())
    }

    pub(super) fn for_publish(parent: &File, name: &str) -> io::Result<File> {
        partial(parent, name, false)
    }

    pub(super) fn destination_exists(parent: &File, name: &str) -> io::Result<bool> {
        match fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => Ok(true),
            Err(rustix::io::Errno::NOENT) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    pub(super) fn key(file: &File) -> io::Result<FileKey> {
        let stat = fs::fstat(file)?;
        Ok(FileKey(stat.st_dev as u64, stat.st_ino as u64))
    }

    pub(super) fn partial_key(file: &File) -> io::Result<FileKey> {
        let stat = fs::fstat(file)?;
        if !file.metadata()?.is_file() || stat.st_nlink != 1 {
            return Err(invalid("partial must be a regular, privately linked file"));
        }
        Ok(FileKey(stat.st_dev as u64, stat.st_ino as u64))
    }

    pub(super) fn publish(
        source: &File,
        part: &str,
        file: &File,
        target: &File,
        name: &str,
    ) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            // Publish the verified inode, even if a directory entry is
            // concurrently replaced. Only the kernel's own fd link is followed.
            let key = partial_key(file)?;
            let fd = format!("/proc/self/fd/{}", file.as_raw_fd());
            fs::linkat(fs::CWD, fd.as_str(), target, name, AtFlags::SYMLINK_FOLLOW)?;
            if let Ok(stat) = fs::statat(source, part, AtFlags::SYMLINK_NOFOLLOW)
                && key == FileKey(stat.st_dev as u64, stat.st_ino as u64)
            {
                fs::unlinkat(source, part, AtFlags::empty())?;
            }
        }
        #[cfg(any(target_os = "android", target_os = "macos", target_os = "ios"))]
        {
            if partial_key(&partial(source, part, false)?)? != partial_key(file)? {
                return Err(invalid("partial was replaced before publication"));
            }
            fs::renameat_with(source, part, target, name, fs::RenameFlags::NOREPLACE)?;
        }
        #[cfg(not(any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios"
        )))]
        {
            if partial_key(&partial(source, part, false)?)? != partial_key(file)? {
                return Err(invalid("partial was replaced before publication"));
            }
            fs::linkat(source, part, target, name, AtFlags::empty())?;
            fs::unlinkat(source, part, AtFlags::empty())?;
        }
        target.sync_all()?;
        source.sync_all()
    }

    pub(super) fn publish_directory(
        source: &File,
        part: &str,
        target: &File,
        name: &str,
        expected: FileKey,
    ) -> io::Result<()> {
        if key(&directory(source, part, false)?)? != expected {
            return Err(integrity("staged tree root was replaced"));
        }
        #[cfg(any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios"
        ))]
        {
            fs::renameat_with(source, part, target, name, fs::RenameFlags::NOREPLACE)?;
            target.sync_all()?;
            source.sync_all()
        }
        #[cfg(not(any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios"
        )))]
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(super) fn cleanup(parent: &File, name: &str) -> io::Result<()> {
        let dir = match directory(parent, name, false) {
            Ok(dir) => dir,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        for entry in tree_fs::names(&dir)? {
            let item = open_entry(&dir, &entry)?;
            if item.metadata()?.is_dir() {
                cleanup(&dir, &entry)?;
            } else {
                fs::unlinkat(&dir, &entry, AtFlags::empty())?;
            }
        }
        fs::unlinkat(parent, name, AtFlags::REMOVEDIR)?;
        parent.sync_all()
    }
}

#[cfg(windows)]
mod storage_fs {
    use super::*;
    use std::{
        mem::{offset_of, size_of},
        os::windows::io::{AsRawHandle, FromRawHandle},
        ptr,
    };
    use windows_sys::{
        Wdk::{Foundation::OBJECT_ATTRIBUTES, Storage::FileSystem as nt},
        Win32::{
            Foundation::{
                GENERIC_READ, GENERIC_WRITE, OBJ_CASE_INSENSITIVE, RtlNtStatusToDosError,
                STATUS_NO_MORE_FILES, STATUS_NO_SUCH_FILE, UNICODE_STRING,
            },
            Storage::FileSystem::*,
            System::IO::IO_STATUS_BLOCK,
        },
    };

    fn nt_result(status: i32) -> io::Result<()> {
        if status >= 0 {
            Ok(())
        } else {
            // SAFETY: RtlNtStatusToDosError accepts any NTSTATUS value.
            Err(io::Error::from_raw_os_error(
                unsafe { RtlNtStatusToDosError(status) } as i32,
            ))
        }
    }

    fn child(
        parent: &File,
        name: &str,
        access: u32,
        share: u32,
        disposition: u32,
        kind: u32,
    ) -> io::Result<File> {
        if !valid_component(name) {
            return Err(invalid("invalid Windows file component"));
        }
        let mut wide: Vec<_> = name.encode_utf16().collect();
        let len = u16::try_from(wide.len() * 2).map_err(io::Error::other)?;
        let name = UNICODE_STRING {
            Length: len,
            MaximumLength: len,
            Buffer: wide.as_mut_ptr(),
        };
        let attrs = OBJECT_ATTRIBUTES {
            Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
            RootDirectory: parent.as_raw_handle(),
            ObjectName: &name,
            Attributes: OBJ_CASE_INSENSITIVE,
            ..Default::default()
        };
        let mut handle = ptr::null_mut();
        let mut status = IO_STATUS_BLOCK::default();
        // SAFETY: all buffers and the parent handle live through the synchronous
        // call. FILE_OPEN_REPARSE_POINT opens the named object, never its target.
        nt_result(unsafe {
            nt::NtCreateFile(
                &mut handle,
                access | SYNCHRONIZE,
                &attrs,
                &mut status,
                ptr::null(),
                FILE_ATTRIBUTE_NORMAL,
                share,
                disposition,
                kind | nt::FILE_SYNCHRONOUS_IO_NONALERT | nt::FILE_OPEN_REPARSE_POINT,
                ptr::null(),
                0,
            )
        })?;
        // SAFETY: successful NtCreateFile transfers an owned file handle.
        let file = unsafe { File::from_raw_handle(handle) };
        tree_fs::check_object(&file.metadata()?)?;
        Ok(file)
    }

    pub(super) fn open_entry(parent: &File, name: &str) -> io::Result<File> {
        child(
            parent,
            name,
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            nt::FILE_OPEN,
            0,
        )
    }

    pub(super) fn directory(parent: &File, name: &str, create: bool) -> io::Result<File> {
        child(
            parent,
            name,
            GENERIC_READ | FILE_TRAVERSE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            if create {
                nt::FILE_OPEN_IF
            } else {
                nt::FILE_OPEN
            },
            nt::FILE_DIRECTORY_FILE,
        )
    }

    pub(super) fn partial(parent: &File, name: &str, create: bool) -> io::Result<File> {
        child(
            parent,
            name,
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ,
            if create {
                nt::FILE_OPEN_IF
            } else {
                nt::FILE_OPEN
            },
            nt::FILE_NON_DIRECTORY_FILE,
        )
    }

    pub(super) fn for_publish(parent: &File, name: &str) -> io::Result<File> {
        child(
            parent,
            name,
            GENERIC_READ | GENERIC_WRITE | DELETE,
            FILE_SHARE_READ,
            nt::FILE_OPEN,
            nt::FILE_NON_DIRECTORY_FILE,
        )
    }

    pub(super) fn partial_key(file: &File) -> io::Result<FileKey> {
        let info = file_info(file)?;
        if !file.metadata()?.is_file() || info.nNumberOfLinks != 1 {
            return Err(invalid("partial must be a regular, privately linked file"));
        }
        Ok(info_key(&info))
    }

    pub(super) fn destination_exists(parent: &File, name: &str) -> io::Result<bool> {
        if !valid_component(name) {
            return Err(invalid("invalid Windows file component"));
        }
        let mut wide: Vec<_> = name.encode_utf16().collect();
        let len = u16::try_from(wide.len() * 2).map_err(io::Error::other)?;
        let name = UNICODE_STRING {
            Length: len,
            MaximumLength: len,
            Buffer: wide.as_mut_ptr(),
        };
        // Query the directory, not the child: even a dangling link, an
        // exclusively opened file or a cloud placeholder occupies its name.
        // The parent need not have list access. Open it by its empty relative
        // name to get a fresh handle with its own NT filename filter.
        let empty_name = UNICODE_STRING {
            Length: 0,
            MaximumLength: 0,
            Buffer: ptr::null_mut(),
        };
        let attrs = OBJECT_ATTRIBUTES {
            Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
            RootDirectory: parent.as_raw_handle(),
            ObjectName: &empty_name,
            Attributes: OBJ_CASE_INSENSITIVE,
            ..Default::default()
        };
        let mut handle = ptr::null_mut();
        let mut status = IO_STATUS_BLOCK::default();
        // SAFETY: the parent handle and all buffers live through the synchronous open.
        nt_result(unsafe {
            nt::NtOpenFile(
                &mut handle,
                FILE_LIST_DIRECTORY | SYNCHRONIZE,
                &attrs,
                &mut status,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                nt::FILE_DIRECTORY_FILE
                    | nt::FILE_SYNCHRONOUS_IO_NONALERT
                    | nt::FILE_OPEN_REPARSE_POINT,
            )
        })?;
        // SAFETY: successful NtOpenFile transfers an owned directory handle.
        let directory = unsafe { File::from_raw_handle(handle) };
        let mut status = IO_STATUS_BLOCK::default();
        // Aligned FILE_NAMES_INFORMATION buffer, including a 255-unit name.
        let mut entry = [0u64; 68];
        // SAFETY: all buffers and the directory handle outlive this query.
        let result = unsafe {
            nt::NtQueryDirectoryFile(
                directory.as_raw_handle(),
                ptr::null_mut(),
                None,
                ptr::null(),
                &mut status,
                entry.as_mut_ptr().cast(),
                size_of_val(&entry) as u32,
                nt::FileNamesInformation,
                true,
                &name,
                true,
            )
        };
        if matches!(result, STATUS_NO_SUCH_FILE | STATUS_NO_MORE_FILES) {
            return Ok(false);
        }
        match nt_result(result) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub(super) fn key(file: &File) -> io::Result<FileKey> {
        Ok(info_key(&file_info(file)?))
    }

    fn file_info(file: &File) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: file is a live handle and info is writable.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(info)
    }

    fn info_key(info: &BY_HANDLE_FILE_INFORMATION) -> FileKey {
        FileKey(
            info.dwVolumeSerialNumber as u64,
            (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        )
    }

    pub(super) fn publish(
        _source: &File,
        _part: &str,
        file: &File,
        target: &File,
        name: &str,
    ) -> io::Result<()> {
        if !valid_component(name) {
            return Err(invalid("invalid final filename"));
        }
        let wide: Vec<_> = name.encode_utf16().collect();
        let len = (offset_of!(nt::FILE_RENAME_INFORMATION, FileName) + wide.len() * 2)
            .max(size_of::<nt::FILE_RENAME_INFORMATION>());
        let mut storage = vec![0u64; len.div_ceil(8)];
        let info = storage.as_mut_ptr().cast::<nt::FILE_RENAME_INFORMATION>();
        let mut status = IO_STATUS_BLOCK::default();
        // SAFETY: the aligned buffer includes the trailing UTF-16 name and
        // both handles stay live. The zero ReplaceIfExists flag is exclusive.
        unsafe {
            (*info).RootDirectory = target.as_raw_handle();
            (*info).FileNameLength = (wide.len() * 2) as u32;
            ptr::copy_nonoverlapping(
                wide.as_ptr(),
                ptr::addr_of_mut!((*info).FileName).cast(),
                wide.len(),
            );
            nt_result(nt::NtSetInformationFile(
                file.as_raw_handle(),
                &mut status,
                info.cast(),
                len as u32,
                nt::FileRenameInformation,
            ))
        }
    }

    pub(super) fn publish_directory(
        source: &File,
        part: &str,
        target: &File,
        name: &str,
        expected: FileKey,
    ) -> io::Result<()> {
        let directory = child(
            source,
            part,
            GENERIC_READ | DELETE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            nt::FILE_OPEN,
            nt::FILE_DIRECTORY_FILE,
        )?;
        if key(&directory)? != expected {
            return Err(integrity("staged tree root was replaced"));
        }
        publish(source, part, &directory, target, name)
    }

    pub(super) fn cleanup(parent: &File, name: &str) -> io::Result<()> {
        let file = match child(
            parent,
            name,
            GENERIC_READ | DELETE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            nt::FILE_OPEN,
            0,
        ) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        if file.metadata()?.is_dir() {
            for entry in tree_fs::names(&file)? {
                cleanup(&file, &entry)?;
            }
        }
        let info = FILE_DISPOSITION_INFO { DeleteFile: true };
        // SAFETY: the file is a live DELETE-capable handle within the task tree.
        if unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle(),
                FileDispositionInfo,
                (&raw const info).cast(),
                size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) use tests::Session as TestFileSession;

#[cfg(test)]
mod tests {
    use super::super::leases::LeaseRegistry;
    use super::*;
    use std::fs;
    use tokio::{io::duplex, task::JoinHandle};

    const PEER: &str = "test-peer";
    const WAIT: Duration = Duration::from_secs(10);

    pub(crate) struct Session {
        id: ConnectionId,
        shutdown: CancellationToken,
        service: JoinHandle<Result<(), IpcError>>,
        companion: JoinHandle<Result<(), IpcError>>,
    }

    impl Session {
        pub(crate) async fn paused_receiver(
            directory: PathBuf,
            entered: Arc<tokio::sync::Notify>,
            resume: Arc<tokio::sync::Notify>,
        ) -> (Arc<ServiceFileDataHub>, Self) {
            let hub = Arc::new(ServiceFileDataHub::new());
            let mut storage = LocalFsFileStorageBackend::new(Some(directory));
            storage.pause_receive_dir = Some((entered, resume));
            let session = Self::start(&hub, &LeaseRegistry::new(), Arc::new(storage)).await;
            (hub, session)
        }

        pub(in crate::windows_service) async fn start(
            hub: &Arc<ServiceFileDataHub>,
            registry: &LeaseRegistry,
            storage: Arc<LocalFsFileStorageBackend>,
        ) -> Self {
            let client = ValidatedPipeClient {
                pid: 73,
                session_id: 1,
            };
            let lease = ConnectionLeaseGuard::allocate(registry.clone());
            let id = lease.connection_id();
            let shutdown = CancellationToken::new();
            let (service_io, companion_io) = duplex(64 * 1024);
            let service = tokio::spawn({
                let hub = hub.clone();
                let shutdown = shutdown.clone();
                async move {
                    hub.serve_connection(service_io, FrameReader::new(), client, lease, shutdown)
                        .await
                }
            });
            let companion = tokio::spawn({
                let shutdown = shutdown.clone();
                async move {
                    CompanionFileDataClient::new(storage)
                        .run(companion_io, shutdown)
                        .await
                }
            });
            tokio::time::timeout(WAIT, async {
                while hub.current().ok().map(|attachment| attachment.id) != Some(id) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            Self {
                id,
                shutdown,
                service,
                companion,
            }
        }

        pub(crate) async fn stop(self) {
            self.shutdown.cancel();
            tokio::time::timeout(WAIT, async {
                for task in [self.service, self.companion] {
                    match task.await.unwrap() {
                        Ok(()) => (),
                        Err(IpcError::Io(error))
                            if error.kind() == io::ErrorKind::UnexpectedEof =>
                        {
                            ()
                        }
                        Err(error) => panic!("file data teardown failed: {error}"),
                    }
                }
            })
            .await
            .unwrap();
        }
    }

    #[test]
    fn conditional_trim_requires_an_unchanged_complete_read_and_confirmation() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("stage");
        fs::write(&path, b"abc-tail").unwrap();
        let read = |count| {
            let file = File::options().read(true).write(true).open(&path).unwrap();
            let version =
                tree_fs::FileVersion::from_handle(&file, &file.metadata().unwrap()).unwrap();
            let mut hash = blake3::Hasher::new();
            hash.update(b"abc");
            TrimRead {
                task: "task".into(),
                path: "stage".into(),
                bytes: 3,
                version,
                file,
                digest: Arc::new(Mutex::new((count, hash))),
            }
        };
        let expected = blake3::hash(b"abc");
        let cancel = CancellationToken::new();
        assert!(read(2).confirm(expected, &cancel).is_err());
        assert!(read(3).confirm(blake3::hash(b"bad"), &cancel).is_err());
        let modified = read(3);
        modified.file.set_len(9).unwrap();
        assert!(modified.confirm(expected, &cancel).is_err());
        let stopped = cancel.child_token();
        stopped.cancel();
        assert!(read(3).confirm(expected, &stopped).is_err());
        assert_eq!(fs::metadata(&path).unwrap().len(), 9);
        read(3).confirm(expected, &cancel).unwrap();
        assert_eq!(fs::read(path).unwrap(), b"abc");
    }

    #[tokio::test]
    async fn dirty_flush_is_a_barrier_only_for_its_own_task() {
        let dir = tempfile::tempdir().unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        let mut storage = LocalFsFileStorageBackend::new(Some(dir.path().into()));
        storage.pause_flush = Some((entered.clone(), resume.clone()));
        let hub = Arc::new(ServiceFileDataHub::new());
        let session = Session::start(&hub, &LeaseRegistry::new(), Arc::new(storage)).await;
        tokio::time::timeout(WAIT, async {
            let link = hub.link().unwrap();
            let sync = |stream_id, task: &str, name: &str, offset| FileDataControl::SyncReceive {
                stream_id,
                task_id: task.into(),
                relative_path: name.into(),
                offset,
                close: false,
            };
            let mut large = hub
                .open_receive_stream("large", Path::new("one"), 1, 0)
                .await
                .unwrap();
            large.writer.write_all(b"a").await.unwrap();
            let first = link.call(hub.next_id(), sync(large.stream_id, "large", "one", 1));
            tokio::pin!(first);
            tokio::select! {
                result = &mut first => panic!("flush completed early: {result:?}"),
                _ = entered.notified() => {}
            }
            // Even a malformed later offset must not be decided ahead of the dirty flush.
            let later = link.call(hub.next_id(), sync(large.stream_id, "large", "one", 0));
            tokio::pin!(later);
            let independent = async {
                let mut small = hub
                    .open_receive_stream("small", Path::new("two"), 1, 0)
                    .await
                    .unwrap();
                small.writer.write_all(b"b").await.unwrap();
                let stream_id = small.stream_id;
                assert_eq!(
                    link.call(hub.next_id(), sync(stream_id, "small", "two", 1))
                        .await
                        .unwrap(),
                    FileDataControl::ReceiveSynced {
                        stream_id,
                        offset: 1
                    }
                );
                small.writer.shutdown().await.unwrap();
                let digest = blake3::hash(b"b").to_hex().to_string();
                let saved = hub
                    .finish_receive_stream(stream_id, Some(&digest))
                    .await
                    .unwrap();
                assert_eq!(fs::read(saved).unwrap(), b"b");
            };
            tokio::select! {
                biased;
                result = &mut later => panic!("same task crossed its barrier: {result:?}"),
                _ = independent => {}
            }
            resume.notify_one();
            assert!(matches!(
                first.await.unwrap(),
                FileDataControl::ReceiveSynced { offset: 1, .. }
            ));
            assert!(later.await.is_err());
            large.writer.shutdown().await.unwrap();
            let digest = blake3::hash(b"a").to_hex().to_string();
            let saved = hub
                .finish_receive_stream(large.stream_id, Some(&digest))
                .await
                .unwrap();
            assert_eq!(fs::read(saved).unwrap(), b"a");
        })
        .await
        .unwrap();
        session.stop().await;
    }

    #[tokio::test]
    async fn stalled_publication_does_not_block_another_live_writer() {
        let dir = tempfile::tempdir().unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        let mut storage = LocalFsFileStorageBackend::new(Some(dir.path().into()));
        storage.pause_finish = Some((entered.clone(), resume.clone()));
        let storage = Arc::new(storage);
        let hub = Arc::new(ServiceFileDataHub::new());
        let session = Session::start(&hub, &LeaseRegistry::new(), storage.clone()).await;
        tokio::time::timeout(WAIT, async {
            let mut large = hub
                .open_receive_stream("large", Path::new("one"), 1, 0)
                .await
                .unwrap();
            large.writer.write_all(b"a").await.unwrap();
            large.writer.shutdown().await.unwrap();
            let finish = tokio::spawn({
                let hub = hub.clone();
                async move {
                    let hash = blake3::hash(b"a").to_hex().to_string();
                    hub.finish_receive_stream(large.stream_id, Some(&hash))
                        .await
                        .unwrap()
                }
            });
            entered.notified().await;
            let mut small = hub
                .open_receive_stream("small", Path::new("two"), 2, 0)
                .await
                .unwrap();
            small.writer.write_all(b"b").await.unwrap();
            let stream_id = small.stream_id;
            let sync = |offset| FileDataControl::SyncReceive {
                stream_id,
                task_id: "small".into(),
                relative_path: "two".into(),
                offset,
                close: false,
            };
            let link = hub.link().unwrap();
            assert!(link.call(hub.next_id(), sync(2)).await.is_err());
            assert_eq!(
                link.call(hub.next_id(), sync(1)).await.unwrap(),
                FileDataControl::ReceiveSynced {
                    stream_id,
                    offset: 1
                }
            );
            small.writer.write_all(b"c").await.unwrap();
            small.writer.shutdown().await.unwrap();
            let digest = blake3::hash(b"bc").to_hex().to_string();
            let saved = hub
                .finish_receive_stream(stream_id, Some(&digest))
                .await
                .unwrap();
            assert_eq!(fs::read(saved).unwrap(), b"bc");
            assert!(!finish.is_finished());
            resume.notify_one();
            assert_eq!(fs::read(finish.await.unwrap()).unwrap(), b"a");
            assert!(storage.partials.lock().unwrap().is_empty());
        })
        .await
        .unwrap();
        session.stop().await;
    }

    #[tokio::test]
    async fn bulk_returns_wait_for_rpc_capacity_and_retire_only_unused_sources() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("entry");
        fs::write(&path, b"x").unwrap();
        let storage = Arc::new(LocalFsFileStorageBackend::new(None));
        let paths = vec![path; 128];
        storage.authorize_share_paths(PEER, &paths).unwrap();
        let hub = Arc::new(ServiceFileDataHub::new());
        let session = Session::start(&hub, &LeaseRegistry::new(), storage.clone()).await;
        let share = hub.submit_share(PEER, paths).await.unwrap();
        let link = hub.link().unwrap();
        let ids: Vec<_> = (0..COLLAB_MAX_INFLIGHT_RPCS)
            .map(|_| hub.next_id())
            .collect();
        for &id in &ids {
            link.routes
                .lock()
                .unwrap()
                .pending
                .insert(id, oneshot::channel().0);
        }
        for index in 4..128 {
            hub.release_share_entry(share.clone(), index);
        }
        tokio::task::yield_now().await;
        assert_eq!(storage.sources.0.lock().unwrap().submitted.len(), 128);
        for id in ids {
            link.routes.lock().unwrap().pending.remove(&id);
        }
        link.capacity.notify_one();
        tokio::time::timeout(WAIT, async {
            while !link.returns.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(storage.sources.0.lock().unwrap().submitted.len(), 4);
        for index in 0..4 {
            assert!(storage.sources.entry(&share, index).is_ok());
        }
        session.stop().await;
    }

    #[test]
    fn cancelled_approval_cannot_be_submitted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"source").unwrap();
        let sources = ShareSources::default();
        let cancel = Arc::new(AtomicBool::new(false));
        sources
            .authorize_cancellable(PEER, std::slice::from_ref(&path), cancel.clone())
            .unwrap();
        cancel.store(true, Ordering::Release);
        assert!(sources.submit(PEER, &[path]).is_err());
    }

    #[test]
    fn share_limit_counts_scoped_entries_and_releases_capacity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"source").unwrap();
        let storage = LocalFsFileStorageBackend::new(None);
        let filled = vec![path.clone(); MAX_SHARE_RECORDS];
        storage.authorize_share_paths(PEER, &filled).unwrap();
        let share = storage.record_share(PEER, &filled).unwrap();
        let single = [path.clone()];
        storage.authorize_share_paths(PEER, &single).unwrap();
        assert!(storage.record_share(PEER, &single).is_err());
        assert!(storage.release_share_entry(&share, 0));
        assert!(storage.sources.entry(&share, 0).is_err());
        assert!(storage.sources.entry(&share, 1).is_ok());

        storage.authorize_share_paths(PEER, &single).unwrap();
        let new_share = storage.record_share(PEER, &single).unwrap();
        assert_ne!(share, new_share);
        assert!(storage.sources.entry(&new_share, 1).is_err());
        assert!(
            storage
                .sources
                .entry(&new_share, 0)
                .unwrap()
                .match_path(&dir.path().join("other"))
                .is_err()
        );
        storage.release_share(&share);
        assert_eq!(storage.sources.0.lock().unwrap().submitted.len(), 1);
    }

    #[test]
    fn publication_selects_first_free_name_after_ten_thousand_collisions() {
        let mut probes = 0;
        let mut intents = Vec::new();
        let saved = publish_at_first_free_name(
            None,
            "report.pdf",
            &CancellationToken::new(),
            |_| {
                probes += 1;
                Ok(probes < 10_000)
            },
            |candidate| {
                intents.push(candidate.to_owned());
                Ok(())
            },
            |candidate| match candidate {
                // Another receiver claimed this candidate after the probe.
                "report (10000).pdf" => Err(io::ErrorKind::AlreadyExists.into()),
                "report (10001).pdf" => Ok(()),
                _ => panic!("unexpected publication attempt: {candidate}"),
            },
        )
        .unwrap();
        assert_eq!(saved, "report (10001).pdf");
        assert_eq!(probes, 10_001);
        assert_eq!(intents, ["report (10000).pdf", "report (10001).pdf"]);
    }

    #[test]
    fn cancellation_after_occupied_name_stops_before_next_probe() {
        let cancel = CancellationToken::new();
        let error = publish_at_first_free_name(
            None,
            "report.pdf",
            &cancel,
            |candidate| {
                assert_eq!(candidate, "report.pdf");
                cancel.cancel();
                Ok(true)
            },
            |_| panic!("occupied name must not be journaled"),
            |_| panic!("occupied name must not be published"),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }

    #[tokio::test]
    async fn publish_tree_moves_nested_files_and_empty_directory_and_records_lookup() {
        let dir = tempfile::tempdir().unwrap();
        let storage = LocalFsFileStorageBackend::new(Some(dir.path().into()));
        let task = "nested-tree";
        let name = "received";
        let cancel = CancellationToken::new();
        storage
            .bind_receive_directory(task, dir.path(), Some(true))
            .unwrap();
        for path in ["sub", "sub/empty_nested"] {
            storage
                .make_tree_directory(task, Path::new(path))
                .await
                .unwrap();
        }

        let files = [
            ("sub/first.txt", b"first file".as_slice()),
            ("sub/second.txt", b"second file".as_slice()),
        ];
        let mut total_bytes = 0;
        for (path, bytes) in files {
            let path = Path::new(path);
            let size = bytes.len() as u64;
            let (offset, mut writer) = storage.open_receive(task, path, size, 0).await.unwrap();
            assert_eq!(offset, 0);
            writer.write_all(bytes).await.unwrap();
            writer.shutdown().await.unwrap();
            drop(writer);
            storage
                .verify_tree_file(task, path, size, blake3::hash(bytes), &cancel)
                .await
                .unwrap();
            total_bytes += size;
        }

        let foreign = dir
            .path()
            .join(PARTIAL_DIR)
            .join(task)
            .join("tree/sub/notes.txt");
        fs::write(&foreign, b"foreign").unwrap();
        assert!(storage.publish_tree(task, name, &cancel).await.is_err());
        assert!(!dir.path().join(name).exists());
        assert!(storage.cleanup_partial(task).await.is_err());
        assert_eq!(fs::read(&foreign).unwrap(), b"foreign");
        fs::remove_file(foreign).unwrap();
        let saved = storage.publish_tree(task, name, &cancel).await.unwrap();
        assert!(storage.partials.lock().unwrap().is_empty());
        assert_eq!(saved, dir.path().join(name));
        for (path, bytes) in files {
            assert_eq!(fs::read(saved.join(path)).unwrap(), bytes);
        }
        assert!(
            fs::read_dir(saved.join("sub/empty_nested"))
                .unwrap()
                .next()
                .is_none()
        );
        assert!(
            !dir.path()
                .join(PARTIAL_DIR)
                .join(task)
                .join("tree")
                .exists()
        );
        let reopened = LocalFsFileStorageBackend::new(Some(dir.path().into()));
        assert_eq!(
            reopened
                .lookup_published(task, name, total_bytes, true)
                .await
                .unwrap(),
            Some(saved)
        );
    }

    #[tokio::test]
    async fn directed_tree_uses_conn_four_in_both_directions_and_never_replaces_a_directory() {
        use crate::file_transfer::{TreeEntry, TreeKind};
        use sha2::{Digest, Sha256};

        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let dest = dir.path().join("receive");
        fs::create_dir_all(source.join("sub/empty")).unwrap();
        fs::create_dir_all(dest.join("tree")).unwrap();
        fs::write(dest.join("tree/keep"), b"keep").unwrap();
        let payload = b"tree bytes across Conn #4";
        fs::write(source.join("sub/data"), payload).unwrap();
        let storage = Arc::new(LocalFsFileStorageBackend::new(Some(dest.clone())));
        let hub = Arc::new(ServiceFileDataHub::new());
        let backend = hub.into_native_file_transfer_backend();
        let session = Session::start(&hub, &LeaseRegistry::new(), storage.clone()).await;
        tokio::time::timeout(WAIT, async {
            storage
                .authorize_share_paths(PEER, &[source.clone()])
                .unwrap();
            let share = hub.submit_share(PEER, vec![source.clone()]).await.unwrap();
            let (descriptor, manifest) =
                hub.describe_share_entry(&share, 0, &source).await.unwrap();
            assert_eq!(descriptor.tree_entries, Some(3));
            assert_eq!(descriptor.size, payload.len() as u64);
            let id = (manifest
                .iter()
                .position(|entry| entry.name == "data")
                .unwrap()
                + 1) as u64;
            assert!(
                hub.open_tree_send_stream(&share, 0, id, Path::new("sub/empty"), 0)
                    .await
                    .is_err()
            );
            let mut reader = hub
                .open_tree_send_stream(&share, 0, id, Path::new("sub/data"), 0)
                .await
                .unwrap()
                .reader;
            let mut received = Vec::new();
            reader.read_to_end(&mut received).await.unwrap();
            assert_eq!(received, payload);

            let mut offer = file_offer("0123456789abcdef0123456789abcdef", "tree", payload);
            offer.tree_entries = Some(3);
            let mut sink = backend.accept_inbound(&offer, PEER).await.unwrap();
            sink.begin_entry(&TreeEntry {
                id: 1,
                parent: 0,
                name: "sub".into(),
                kind: TreeKind::Directory,
            })
            .unwrap();
            sink.finish_entry().await.unwrap();
            sink.begin_entry(&TreeEntry {
                id: 2,
                parent: 1,
                name: "empty".into(),
                kind: TreeKind::Directory,
            })
            .unwrap();
            sink.finish_entry().await.unwrap();
            sink.begin_entry(&TreeEntry {
                id: 3,
                parent: 1,
                name: "data".into(),
                kind: TreeKind::File {
                    size: received.len() as u64,
                    sha256: hex::encode(Sha256::digest(&received)),
                },
            })
            .unwrap();
            sink.write(0, received).await.unwrap();
            sink.finish_entry().await.unwrap();
            assert!(!dest.join("tree (2)").exists());
            assert_eq!(sink.save().await.unwrap(), "tree (2)");
            assert_eq!(fs::read(dest.join("tree (2)/sub/data")).unwrap(), payload);
            assert!(dest.join("tree (2)/sub/empty").is_dir());
            assert!(storage.partials.lock().unwrap().is_empty());
            assert_eq!(fs::read(dest.join("tree/keep")).unwrap(), b"keep");
        })
        .await
        .unwrap();
        session.stop().await;
    }

    #[tokio::test]
    async fn companion_restarts_from_the_recorded_root_and_offset_and_can_export_the_saved_receipt()
    {
        use crate::file_transfer::{ReceiveCheckpoint, TaskIdentity};
        use sha2::{Digest, Sha256};

        let dir = tempfile::tempdir().unwrap();
        let unrelated = tempfile::tempdir().unwrap();
        let hub = Arc::new(ServiceFileDataHub::new());
        let registry = LeaseRegistry::new();
        let backend = hub.into_native_file_transfer_backend();
        let first = Session::start(
            &hub,
            &registry,
            Arc::new(LocalFsFileStorageBackend::new(Some(dir.path().into()))),
        )
        .await;
        let bytes = b"durable companion bytes";
        let offer = file_offer("00112233445566778899aabbccddeeff", "saved.txt", bytes);
        let mut checkpoint = ReceiveCheckpoint {
            identity: TaskIdentity {
                offer: offer.clone(),
                peer: PEER.into(),
                attempts: 1,
                guest_grant: None,
            },
            offset: 7,
            prefix: hex::encode(Sha256::digest(&bytes[..7])),
            next_entry: 1,
            current_offset: None,
        };
        let mut sink = backend.accept_inbound(&offer, PEER).await.unwrap();
        sink.write(0, bytes[..7].to_vec()).await.unwrap();
        sink.persist(&checkpoint).await.unwrap();
        // These bytes may reach storage but have not advanced the service journal.
        sink.write(7, b"uncommitted".to_vec()).await.unwrap();
        drop(sink);
        first.stop().await;

        let next = Session::start(
            &hub,
            &registry,
            Arc::new(LocalFsFileStorageBackend::new(Some(
                unrelated.path().into(),
            ))),
        )
        .await;
        let (mut resumed, _) = backend
            .reopen_inbound(&checkpoint, dir.path(), &[])
            .await
            .unwrap();
        resumed.write(7, bytes[7..].to_vec()).await.unwrap();
        checkpoint.offset = offer.size;
        checkpoint.prefix.clone_from(&offer.sha256);
        resumed.persist(&checkpoint).await.unwrap();
        let saved_name = resumed.save().await.unwrap();
        let receipt = checkpoint.receipt(saved_name);
        let saved = dir.path().join(&receipt.saved_name);
        assert_eq!(
            backend.lookup_published(&offer, dir.path()).await.unwrap(),
            Some(saved.clone())
        );
        let mut output = Vec::new();
        hub.stage_saved_into(&receipt, &saved, &mut output, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(output, bytes);
        let spool = unrelated.path().join("private-spool");
        fs::write(&spool, []).unwrap();
        hub.stage_saved_file(&receipt, &saved, &spool, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(fs::read(&spool).unwrap(), bytes);
        let mut changed = bytes.to_vec();
        changed[0] ^= 1;
        fs::write(&saved, changed).unwrap();
        assert!(matches!(
            hub.stage_saved_file(&receipt, &saved, &spool, CancellationToken::new()).await,
            Err(IpcError::Io(error)) if error.kind() == io::ErrorKind::InvalidData
        ));
        backend
            .cleanup_partial_at(&offer.id, dir.path())
            .await
            .unwrap();
        assert!(!dir.path().join(PARTIAL_DIR).join(&offer.id).exists());
        assert!(saved.exists());
        next.stop().await;
    }

    #[tokio::test]
    async fn detached_fast_fails_every_operation() {
        let hub = ServiceFileDataHub::new();
        assert!(!hub.is_attached());
        assert!(matches!(
            hub.receive_dir(),
            Err(IpcError::NoInteractiveCompanion)
        ));
        assert!(matches!(
            hub.set_receive_dir(None).await,
            Err(IpcError::NoInteractiveCompanion)
        ));
        assert!(matches!(
            hub.submit_share(PEER, vec![]).await,
            Err(IpcError::NoInteractiveCompanion)
        ));
        assert!(matches!(
            hub.offer_inbound("", PEER, vec![], 0).await,
            Err(IpcError::NoInteractiveCompanion)
        ));
        assert!(matches!(
            hub.open_send_stream("", 0, Path::new("source"), 0).await,
            Err(IpcError::NoInteractiveCompanion)
        ));
        assert!(matches!(
            hub.open_receive_stream("", Path::new("../bad"), 0, 0).await,
            Err(IpcError::NoInteractiveCompanion)
        ));
        assert!(matches!(
            hub.finish_receive_stream(0, None).await,
            Err(IpcError::NoInteractiveCompanion)
        ));
        assert!(matches!(
            hub.cleanup_partial("").await,
            Err(IpcError::NoInteractiveCompanion)
        ));
    }

    fn file_offer(id: &str, name: &str, bytes: &[u8]) -> FileOffer {
        use sha2::{Digest, Sha256};
        FileOffer {
            id: id.into(),
            name: name.into(),
            size: bytes.len() as u64,
            sha256: hex::encode(Sha256::digest(bytes)),
            selected_destination: false,
            tree_entries: None,
        }
    }

    #[tokio::test]
    async fn native_backend_reports_detached_before_validating_paths() {
        let hub = Arc::new(ServiceFileDataHub::new());
        let backend = hub.into_native_file_transfer_backend();
        let offer = file_offer("0123456789abcdef0123456789abcdef", "../bad", b"test");
        let errors = [
            backend.receive_directory().err(),
            backend.set_receive_directory(None).await.err(),
            backend.accept_inbound(&offer, PEER).await.err(),
            backend.cleanup_partial(&offer.id).await.err(),
            backend
                .open_send_stream(&offer.id, Path::new("source"), 0)
                .await
                .err(),
        ];
        for error in errors {
            let error = error.expect("operation must require Conn #4");
            assert_eq!(error.kind(), io::ErrorKind::NotConnected);
            assert_eq!(error.to_string(), ERR_NO_INTERACTIVE_COMPANION);
        }
    }

    #[tokio::test]
    async fn native_backend_offers_resumes_publishes_and_cleans_up_through_conn_four() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(LocalFsFileStorageBackend::new(Some(dir.path().into())));
        let hub = Arc::new(ServiceFileDataHub::new());
        let backend = hub.into_native_file_transfer_backend();
        let session = Session::start(&hub, &LeaseRegistry::new(), storage.clone()).await;
        tokio::time::timeout(WAIT, async {
            let bytes = b"first and second";
            let offer = file_offer("0123456789abcdef0123456789abcdef", "received.txt", bytes);
            let target = dir.path().join("receives");
            fs::create_dir(&target).unwrap();
            assert_eq!(
                backend
                    .set_receive_directory(Some(target.clone()))
                    .await
                    .unwrap(),
                target
            );
            assert_eq!(
                backend.receive_directory().unwrap().as_deref(),
                Some(target.as_path())
            );

            let mut receive = backend.accept_inbound(&offer, PEER).await.unwrap();
            receive.write(0, bytes[..5].to_vec()).await.unwrap();
            receive.checkpoint(5).await.unwrap();
            assert!(!target.join(&offer.name).exists());
            assert_eq!(receive.resume(4, "").await, Err(FileError::UnknownTask));
            use sha2::{Digest, Sha256};
            receive
                .resume(5, &hex::encode(Sha256::digest(&bytes[..5])))
                .await
                .unwrap();
            receive.write(5, bytes[5..].to_vec()).await.unwrap();
            assert_eq!(receive.save().await.unwrap(), offer.name);
            let saved = target.join(&offer.name);
            assert_eq!(receive.local_path(), Some(saved.as_path()));
            assert_eq!(fs::read(&saved).unwrap(), bytes);
            backend.cleanup_partial(&offer.id).await.unwrap();
            assert_eq!(fs::read(&saved).unwrap(), bytes);

            let other = file_offer("abcdef0123456789abcdef0123456789", "discarded.txt", bytes);
            let mut receive = backend.accept_inbound(&other, PEER).await.unwrap();
            receive.write(0, bytes[..5].to_vec()).await.unwrap();
            receive.discard().await.unwrap();
            assert!(!target.join(PARTIAL_DIR).join(&other.id).exists());
            assert!(!target.join(&other.name).exists());

            assert!(
                backend
                    .open_send_stream(&offer.id, &saved, 0)
                    .await
                    .is_err()
            );
            let paths = vec![saved.clone()];
            storage.authorize_share_paths(PEER, &paths).unwrap();
            let share = hub.submit_share(PEER, paths).await.unwrap();
            let (len, mut reader) = backend.open_send_stream(&share, &saved, 5).await.unwrap();
            let mut suffix = Vec::new();
            reader.read_to_end(&mut suffix).await.unwrap();
            assert_eq!(len, bytes.len() as u64);
            assert_eq!(suffix, &bytes[5..]);
        })
        .await
        .unwrap();
        session.stop().await;
    }

    #[tokio::test]
    async fn round_trip_replenishes_both_windows_and_publishes_verified_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(LocalFsFileStorageBackend::new(Some(dir.path().into())));
        let hub = Arc::new(ServiceFileDataHub::new());
        let registry = LeaseRegistry::new();
        let session = Session::start(&hub, &registry, storage.clone()).await;
        tokio::time::timeout(WAIT, async {
            let payload: Vec<_> = (0..(9 * COLLAB_CHUNK_MAX_PAYLOAD + 7))
                .map(|index| (index % 241) as u8)
                .collect();
            let target = dir.path().join("received");
            fs::create_dir(&target).unwrap();
            assert_eq!(
                hub.set_receive_dir(Some(target.clone())).await.unwrap(),
                Some(target.clone())
            );
            assert_eq!(hub.receive_dir().unwrap(), Some(target.clone()));

            let input = dir.path().join("input.bin");
            fs::write(&input, &payload).unwrap();
            storage
                .authorize_share_paths(PEER, std::slice::from_ref(&input))
                .unwrap();
            let task = hub.submit_share(PEER, vec![input.clone()]).await.unwrap();
            let mut send = hub.open_send_stream(&task, 0, &input, 0).await.unwrap();
            assert_eq!(send.total_bytes, payload.len() as u64);
            let mut received = Vec::new();
            send.reader.read_to_end(&mut received).await.unwrap();
            assert_eq!(received, payload);

            let destination = Path::new("nested/output.bin");
            fs::create_dir(target.join("nested")).unwrap();
            fs::write(target.join(destination), b"keep existing").unwrap();
            let size = payload.len() as u64;
            let file = FileDataOfferEntry {
                relative_path: "nested/output.bin".into(),
                size_bytes: size,
                directory: false,
            };
            assert!(
                hub.offer_inbound(&task, PEER, vec![file], size)
                    .await
                    .unwrap()
            );
            let mut receive = hub
                .open_receive_stream(&task, destination, size, 0)
                .await
                .unwrap();
            receive.writer.write_all(&received).await.unwrap();
            receive.writer.shutdown().await.unwrap();
            let wrong = blake3::hash(b"incorrect").to_hex().to_string();
            assert!(matches!(
                hub.finish_receive_stream(receive.stream_id, Some(&wrong)).await,
                Err(IpcError::Io(error)) if error.kind() == io::ErrorKind::InvalidData
            ));
            assert!(!target.join("nested/output (2).bin").exists());

            let mut retry = hub
                .open_receive_stream(&task, destination, size, size)
                .await
                .unwrap();
            retry.writer.shutdown().await.unwrap();
            let digest = blake3::hash(&payload).to_hex().to_string();
            let saved = hub
                .finish_receive_stream(retry.stream_id, Some(&digest))
                .await
                .unwrap();
            assert_eq!(saved, target.join("nested/output (2).bin"));
            assert_eq!(fs::read(saved).unwrap(), payload);
            assert_eq!(
                fs::read(target.join(destination)).unwrap(),
                b"keep existing"
            );
        })
        .await
        .unwrap();
        session.stop().await;
    }

    #[tokio::test]
    async fn resume_uses_durable_offset_and_cleanup_only_removes_that_task() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(LocalFsFileStorageBackend::new(Some(dir.path().into())));
        let hub = Arc::new(ServiceFileDataHub::new());
        let session = Session::start(&hub, &LeaseRegistry::new(), storage).await;
        tokio::time::timeout(WAIT, async {
            let path = Path::new("nested/file.txt");
            let mut first = hub.open_receive_stream("resume", path, 6, 0).await.unwrap();
            first.writer.write_all(b"abc").await.unwrap();
            first.writer.shutdown().await.unwrap();
            assert!(hub.open_receive_stream("resume", path, 6, 1).await.is_err());

            let mut rest = hub.open_receive_stream("resume", path, 6, 3).await.unwrap();
            assert_eq!(rest.written_bytes, 3);
            rest.writer.write_all(b"def").await.unwrap();
            rest.writer.shutdown().await.unwrap();
            assert!(matches!(
                hub.finish_receive_stream(rest.stream_id, None).await,
                Err(IpcError::Io(error)) if error.kind() == io::ErrorKind::InvalidData
            ));
            assert!(matches!(
                hub.link().unwrap().call(hub.next_id(), FileDataControl::FinishStream {
                    stream_id: rest.stream_id,
                    blake3_hex: None,
                }).await,
                Err(IpcError::Io(error)) if error.kind() == io::ErrorKind::InvalidData
            ));
            assert!(!dir.path().join(path).exists());
            let digest = blake3::hash(b"abcdef").to_hex().to_string();
            let saved = hub
                .finish_receive_stream(rest.stream_id, Some(&digest))
                .await
                .unwrap();
            assert_eq!(fs::read(&saved).unwrap(), b"abcdef");

            for task in ["discard", "keep"] {
                let mut stream = hub.open_receive_stream(task, path, 6, 0).await.unwrap();
                stream
                    .writer
                    .write_all(task.as_bytes().get(..2).unwrap())
                    .await
                    .unwrap();
                stream.writer.shutdown().await.unwrap();
            }
            // Hold a staged reader open by withholding credits. Cleanup has to
            // close it before requesting DELETE access to the partial on Windows.
            let read_id = hub.next_id();
            let opened = hub
                .link()
                .unwrap()
                .call(
                    hub.next_id(),
                    FileDataControl::OpenPartialRead {
                        stream_id: read_id,
                        task_id: "discard".into(),
                        relative_path: "nested/file.txt".into(),
                        prefix_bytes: 2,
                    },
                )
                .await
                .unwrap();
            assert!(matches!(
                opened,
                FileDataControl::StreamOpened {
                    stream_id,
                    progress: FileDataStreamOpened::Send { total_bytes: 2 },
                } if stream_id == read_id
            ));
            hub.cleanup_partial("discard").await.unwrap();
            hub.cleanup_partial("discard").await.unwrap();
            assert!(!dir.path().join(PARTIAL_DIR).join("discard").exists());
            let kept = dir.path().join(PARTIAL_DIR).join("keep/nested");
            let entries: Vec<_> = fs::read_dir(kept)
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(entries.len(), 1);
            assert_eq!(fs::read(entries[0].path()).unwrap(), b"ke");
            assert!(saved.is_file());
        })
        .await
        .unwrap();
        session.stop().await;
    }

    #[tokio::test]
    async fn rejects_unsafe_paths_and_shares_without_local_approval() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("not-shared.txt");
        fs::write(&source, b"secret").unwrap();
        let storage = Arc::new(LocalFsFileStorageBackend::new(Some(dir.path().into())));
        let hub = Arc::new(ServiceFileDataHub::new());
        let session = Session::start(&hub, &LeaseRegistry::new(), storage).await;
        tokio::time::timeout(WAIT, async {
            for path in [
                "../escape",
                "/absolute",
                "C:\\escape",
                "\\\\server\\share",
                "a/./b",
                "a//b",
                "NUL.txt",
                "a/../b",
                ".miocube-partial/a",
                "a\0b",
                "",
            ] {
                assert!(
                    hub.open_receive_stream("bad", Path::new(path), 1, 0)
                        .await
                        .is_err(),
                    "{path:?}"
                );
            }
            assert!(hub.submit_share(PEER, vec![source.clone()]).await.is_err());
            assert!(
                hub.open_send_stream("unrecorded", 0, &source, 0)
                    .await
                    .is_err()
            );
        })
        .await
        .unwrap();
        session.stop().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rejects_links_in_staging_and_skips_links_at_final_destination() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_file = outside.path().join("escape");
        fs::write(&outside_file, b"outside").unwrap();
        let task = dir.path().join(PARTIAL_DIR).join("linked");
        fs::create_dir_all(&task).unwrap();
        symlink(outside.path(), task.join("staging-redirect")).unwrap();
        symlink(&outside_file, task.join("linked.part")).unwrap();
        fs::hard_link(&outside_file, task.join("hard.part")).unwrap();
        symlink(outside.path(), dir.path().join("redirect")).unwrap();
        symlink(outside.path().join("missing"), dir.path().join("final")).unwrap();

        let storage = Arc::new(LocalFsFileStorageBackend::new(Some(dir.path().into())));
        let hub = Arc::new(ServiceFileDataHub::new());
        let session = Session::start(&hub, &LeaseRegistry::new(), storage).await;
        tokio::time::timeout(WAIT, async {
            for path in ["staging-redirect/new", "redirect/new", "linked", "hard"] {
                assert!(
                    hub.open_receive_stream("linked", Path::new(path), 1, 0)
                        .await
                        .is_err()
                );
            }
            for name in ["final", "late-link"] {
                let mut stream = hub
                    .open_receive_stream(name, Path::new(name), 1, 0)
                    .await
                    .unwrap();
                stream.writer.write_all(b"x").await.unwrap();
                stream.writer.shutdown().await.unwrap();
                if name == "late-link" {
                    symlink(&outside_file, dir.path().join(name)).unwrap();
                }
                let saved = hub
                    .finish_receive_stream(
                        stream.stream_id,
                        Some(&blake3::hash(b"x").to_hex().to_string()),
                    )
                    .await
                    .unwrap();
                assert_eq!(saved, dir.path().join(format!("{name} (2)")));
                assert_eq!(fs::read(saved).unwrap(), b"x");
                assert!(
                    fs::symlink_metadata(dir.path().join(name))
                        .unwrap()
                        .is_symlink()
                );
            }
            assert_eq!(fs::read(outside_file).unwrap(), b"outside");
            assert!(!outside.path().join("new").exists());
        })
        .await
        .unwrap();
        session.stop().await;
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_max_length_receive_skips_an_exclusively_open_destination() {
        use std::os::windows::fs::OpenOptionsExt;

        let directory = tempfile::tempdir().unwrap();
        let storage = LocalFsFileStorageBackend::new(Some(directory.path().to_owned()));
        for units in 251..=255 {
            let task = format!("receive-{units}");
            let name = format!("{units}-{}💾.txt", "a".repeat(units - 10));
            assert_eq!(name.encode_utf16().count(), units);
            let relative = Path::new(&name);
            let occupied = directory.path().join(relative);
            fs::write(&occupied, b"existing").unwrap();
            let blocker = fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&occupied)
                .unwrap();
            let (_, mut writer) = storage.open_receive(&task, relative, 1, 0).await.unwrap();
            writer.write_all(b"x").await.unwrap();
            writer.shutdown().await.unwrap();
            drop(writer);
            let digest = blake3::hash(b"x").to_hex().to_string();
            let saved = storage
                .finish_receive(&task, relative, Some(&digest))
                .await
                .unwrap();
            let saved_name = saved.file_name().unwrap().to_str().unwrap();
            assert!(saved_name.ends_with(" (2).txt"), "{saved_name}");
            assert!(saved_name.encode_utf16().count() <= 255);
            assert_eq!(fs::read(saved).unwrap(), b"x");
            drop(blocker);
            assert_eq!(fs::read(occupied).unwrap(), b"existing");
        }
    }

    #[tokio::test]
    async fn receive_preference_survives_recreating_the_companion_and_service() {
        use crate::native_file_transfer::{NativeFiles, ReceiveDirectory};

        let dir = tempfile::tempdir().unwrap();
        let preference = dir.path().join("profile").join("receive-dir.json");
        let chosen = dir.path().join("chosen");
        fs::create_dir(&chosen).unwrap();
        let chosen = normalized_absolute(&chosen).unwrap();
        let run = |hub| {
            let storage = Arc::new(
                LocalFsFileStorageBackend::with_receive_preference(preference.clone()).unwrap(),
            );
            async move { Session::start(&hub, &LeaseRegistry::new(), storage).await }
        };
        let hub = Arc::new(ServiceFileDataHub::new());
        let first = run(hub.clone()).await;
        hub.set_receive_dir(Some(chosen.clone())).await.unwrap();
        let files = NativeFiles::open_with_backend(
            crate::admission_gate::AdmissionGate::new(
                iroh::SecretKey::from_bytes(&[7; 32]).public(),
                crate::admission_proof::AdmissionScope::new([1; 32], 1),
                None,
            ),
            crate::business_channel::ChannelContext::new(Default::default()).unwrap(),
            dir.path(),
            None,
            Some(hub.into_native_file_transfer_backend()),
        )
        .unwrap();
        files
            .enable(ReceiveDirectory::Fixed(chosen.clone()))
            .await
            .unwrap();
        assert_eq!(files.external_receive_enabled(), Some(true));
        first.stop().await;
        assert!(files.configured_enabled());
        assert!(!files.enabled());
        assert_eq!(files.external_receive_enabled(), Some(false));
        let reattached = run(hub.clone()).await;
        assert_eq!(files.external_receive_enabled(), Some(true));
        reattached.stop().await;
        drop(files);
        drop(hub);

        let hub = Arc::new(ServiceFileDataHub::new());
        let restarted = run(hub.clone()).await;
        assert_eq!(
            hub.receive_folder().unwrap(),
            Some((
                FileReceiveFolderDto::ChosenDirectory {
                    path: chosen.clone()
                },
                chosen
            ))
        );
        restarted.stop().await;
    }

    #[tokio::test]
    async fn replacing_a_live_session_revokes_streams_and_stale_detach_does_not_win() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(LocalFsFileStorageBackend::new(Some(dir.path().into())));
        let hub = Arc::new(ServiceFileDataHub::new());
        let registry = LeaseRegistry::new();
        let old = Session::start(&hub, &registry, storage.clone()).await;
        let old_id = old.id;
        let mut writer = hub
            .open_receive_stream("interrupted", Path::new("file"), 10, 0)
            .await
            .unwrap()
            .writer;
        writer.write_all(b"first").await.unwrap();

        let next_dir = tempfile::tempdir().unwrap();
        let next = Session::start(
            &hub,
            &registry,
            Arc::new(LocalFsFileStorageBackend::new(Some(next_dir.path().into()))),
        )
        .await;
        assert!(writer.write_all(b"later").await.is_err());
        assert!(!hub.detach(old_id));
        old.stop().await;
        assert!(hub.is_attached());
        assert_eq!(hub.receive_dir().unwrap(), Some(next_dir.path().into()));
        let mut writer = hub
            .open_receive_stream("next", Path::new("empty"), 0, 0)
            .await
            .unwrap();
        writer.writer.shutdown().await.unwrap();
        assert!(
            hub.finish_receive_stream(
                writer.stream_id,
                Some(&blake3::hash(b"").to_hex().to_string())
            )
            .await
            .unwrap()
            .is_file()
        );
        next.stop().await;
        assert!(!hub.is_attached());
    }
}

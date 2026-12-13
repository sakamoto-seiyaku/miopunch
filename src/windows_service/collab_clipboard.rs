//! Conn #3 clipboard host & Session N User Companion runner (MIOPUNCH-293 T5-A).
//!
//! Security boundary (ADR 0028):
//! - `ServiceClipboardHost` runs inside Session 0 LocalSystem Service and NEVER
//!   touches Win32 clipboard APIs, user profile paths, `%TEMP%`, or user disk.
//! - Every local clipboard read, file-root pin/scan, file stream read, delayed
//!   render installation, and virtual file paste runs inside the active Session N
//!   Medium-IL User Companion via `CompanionClipboardRunner`.
//! - When no User Companion Conn #3 is attached, `ServiceClipboardHost` reports
//!   `is_available() == false` and rejects operations immediately with
//!   `ClipboardError::Unavailable`.

use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    path::Path,
    pin::Pin,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use bytes::{Buf, Bytes};
use tokio::sync::{Notify, OnceCell, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

#[cfg(any(windows, test))]
use crate::system_clipboard::LocalClipboardHost;
use crate::{
    clipboard::{
        ClipboardCapability, ClipboardError, ENTRY_TTL, EntryRef, EntryVersion,
        FileSelectionManifest, Format, HostRevision, MAX_FILE_MANIFEST_BYTES, MAX_HTML_BYTES,
        MAX_PNG_BYTES, MAX_TEXT_BYTES, OPERATION_TIMEOUT,
    },
    spool_file::SpoolFile,
    system_clipboard::{
        ClipboardFuture, ClipboardHost, ClipboardLocalFileStream, DelayedEntry, FileChunk,
        PasteLease, PeerPermit, PinnedFileSelection, RenderRequest, Snapshot, SourceRead,
    },
    windows_service::{
        collab_bridge::{
            CollabAttachment, CollabConn, CollabHub, CollabSubsystemHandler, IncomingCollabStream,
        },
        collab_proto::{
            CAP_CLIPBOARD_V1, COLLAB_CHUNK_MAX_PAYLOAD, COLLAB_INLINE_CLIPBOARD_LIMIT,
            ClipboardChunkSubkind, ClipboardPayloadRef, CollabControl,
        },
        ipc::{BinaryChannelKind, IpcError},
    },
};

const MAX_RETAINED_SERVICE_ENTRIES: usize = 8;
const MAX_PINNED_COMPANION_SELECTIONS: usize = 8;
const FORMAT_CHUNK_READ_TIMEOUT: Duration = Duration::from_secs(30);
const RPC_TIMEOUT: Duration = Duration::from_secs(10);
const UNAVAILABLE_REASON: &str = "no active user companion clipboard session";
const COMPANION_FORMATS: &[Format] = &[
    Format::PlainUtf8,
    Format::HtmlFragment,
    Format::ImagePng,
    Format::FileSelection,
];
// ClipboardClearRetired is a local cleanup hint. This extension names the
// service entries that must first be retired in the companion.
const RETIRE_ENTRIES: &str = "clipboard_retire_entries";
// Cancellation uses the connection-local RPC ID, not an assumed selection ID
// (older companions allocate selection IDs independently).
const CANCEL_PIN: &str = "clipboard_cancel_pin";
const ABORT_PASTE: &str = "clipboard_abort_paste";

/// Copies secret text on the interactive Windows desktop without sharing it.
#[cfg(windows)]
pub fn copy_local_only_secret_text(text: &str) -> Result<(), ClipboardError> {
    crate::system_clipboard::RelayHost::copy_local_only_secret_text(text)
}

pub(crate) fn companion_capability(ready: bool) -> ClipboardCapability {
    if ready {
        ClipboardCapability::with_formats("windows-service-companion", COMPANION_FORMATS)
    } else {
        ClipboardCapability::unavailable("windows-service-companion", UNAVAILABLE_REASON)
    }
}

fn retire_companion_entries(conn: &CollabConn, entry_ids: Vec<u64>) {
    if !entry_ids.is_empty() {
        let _ = conn.send_control_reliable(CollabControl::Extension {
            req_id: None,
            kind: RETIRE_ENTRIES.into(),
            payload_json: serde_json::to_string(&entry_ids).expect("serializable clipboard IDs"),
        });
    }
}

fn format_payload_limit(format: Format) -> usize {
    match format {
        Format::PlainUtf8 => MAX_TEXT_BYTES,
        Format::HtmlFragment => MAX_HTML_BYTES,
        Format::ImagePng => MAX_PNG_BYTES,
        Format::FileSelection => MAX_FILE_MANIFEST_BYTES,
    }
}

fn ipc_err_to_clipboard(err: IpcError) -> ClipboardError {
    match err {
        IpcError::Timeout(_) => ClipboardError::Gone,
        IpcError::FrameTooLarge { .. } => ClipboardError::RepresentationTooLarge,
        IpcError::ProtocolViolation(_) | IpcError::Json(_) => ClipboardError::Protocol,
        _ => ClipboardError::Unavailable,
    }
}

/// A Conn #3 ClipboardChunk stream covers exactly [start, end). Reaching the
/// last byte does not imply EOF: only a clean StreamEnd can complete a read.
struct ClipboardChunkReader {
    next_offset: u64,
    end: u64,
    // Keep a failure terminal even if the caller asks for another chunk.
    incoming: Result<IncomingCollabStream, ClipboardChunkError>,
}

#[derive(Clone, Copy)]
enum ClipboardChunkError {
    InvalidRange,
    PastEnd(u64),
    EarlyEnd,
    Read(ClipboardError),
}

impl ClipboardChunkError {
    fn into_clipboard(self) -> ClipboardError {
        match self {
            Self::InvalidRange | Self::PastEnd(_) => ClipboardError::Protocol,
            Self::EarlyEnd => ClipboardError::SourceUnavailable,
            Self::Read(error) => error,
        }
    }

    fn into_io(self) -> std::io::Error {
        match self {
            Self::InvalidRange | Self::PastEnd(_) => std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid clipboard file chunk range",
            ),
            Self::EarlyEnd => unexpected_vfile_eof(),
            Self::Read(error) => clipboard_io_error(error),
        }
    }
}

impl ClipboardChunkReader {
    fn new(incoming: IncomingCollabStream, start: u64, end: u64) -> Result<Self, ClipboardError> {
        if start > end {
            return Err(ClipboardError::Protocol);
        }
        Ok(Self {
            next_offset: start,
            end,
            incoming: Ok(incoming),
        })
    }

    async fn read_chunk(&mut self) -> Result<Option<Vec<u8>>, ClipboardChunkError> {
        let incoming = self.incoming.as_mut().map_err(|error| *error)?;
        let error = match incoming.next_chunk().await {
            Ok(Some(packet))
                if packet.offset_or_seq != self.next_offset || packet.payload.is_empty() =>
            {
                ClipboardChunkError::InvalidRange
            }
            Ok(Some(packet)) => match self.next_offset.checked_add(packet.payload.len() as u64) {
                Some(next) if next <= self.end => {
                    self.next_offset = next;
                    return Ok(Some(packet.payload));
                }
                Some(next) => ClipboardChunkError::PastEnd(next),
                None => ClipboardChunkError::InvalidRange,
            },
            Ok(None) if self.next_offset == self.end => return Ok(None),
            Ok(None) => ClipboardChunkError::EarlyEnd,
            Err(IpcError::ProtocolViolation(reason)) => {
                ClipboardChunkError::Read(match reason.as_str() {
                    "clipboard_transport_failed" => ClipboardError::Transport,
                    "clipboard_access_denied" => ClipboardError::Denied,
                    "clipboard_files_access_denied" => ClipboardError::FilesDenied,
                    "clipboard_files_disabled" => ClipboardError::FilesDisabled,
                    "clipboard_entry_gone" => ClipboardError::Gone,
                    "clipboard_stopped" => ClipboardError::Stopped,
                    _ => ClipboardError::Protocol,
                })
            }
            Err(error) => ClipboardChunkError::Read(ipc_err_to_clipboard(error)),
        };
        self.incoming = Err(error);
        Err(error)
    }

    async fn read_format_chunk_with_timeout(
        &mut self,
    ) -> Result<Option<Vec<u8>>, ClipboardChunkError> {
        match tokio::time::timeout(FORMAT_CHUNK_READ_TIMEOUT, self.read_chunk()).await {
            Ok(result) => result,
            Err(_) => {
                let error = ClipboardChunkError::Read(ClipboardError::Gone);
                self.incoming = Err(error);
                Err(error)
            }
        }
    }
}

async fn read_full_incoming_stream(
    incoming: IncomingCollabStream,
    expected_len: u64,
    max_len: usize,
) -> Result<Vec<u8>, ClipboardError> {
    if expected_len > max_len as u64 {
        return Err(ClipboardError::RepresentationTooLarge);
    }
    let mut reader = ClipboardChunkReader::new(incoming, 0, expected_len)?;
    let mut out = Vec::with_capacity(expected_len as usize);
    while let Some(chunk) =
        reader
            .read_format_chunk_with_timeout()
            .await
            .map_err(|err| match err {
                ClipboardChunkError::PastEnd(end) if end > max_len as u64 => {
                    ClipboardError::RepresentationTooLarge
                }
                ClipboardChunkError::PastEnd(_) => ClipboardError::SourceUnavailable,
                _ => err.into_clipboard(),
            })?
    {
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

async fn send_payload_bytes(
    conn: &Arc<CollabConn>,
    bytes: Vec<u8>,
    stream_id: u64,
    subkind: ClipboardChunkSubkind,
) -> Result<ClipboardPayloadRef, ClipboardError> {
    if bytes.len() <= COLLAB_INLINE_CLIPBOARD_LIMIT {
        return Ok(ClipboardPayloadRef::Inline { data: bytes });
    }
    let total_len = bytes.len() as u64;
    let outgoing = conn
        .open_outgoing_stream(stream_id, BinaryChannelKind::ClipboardChunk, subkind as u8)
        .map_err(ipc_err_to_clipboard)?;
    let conn_clone = conn.clone();
    tokio::spawn(async move {
        let mut offset = 0usize;
        while offset < bytes.len() {
            let end = (offset + COLLAB_CHUNK_MAX_PAYLOAD).min(bytes.len());
            let chunk = &bytes[offset..end];
            if outgoing.send_chunk(offset as u64, chunk).await.is_err() {
                let _ = outgoing.finish_err("clipboard stream send failed").await;
                return;
            }
            offset = end;
        }
        let _ = outgoing.finish_ok().await;
        drop(conn_clone);
    });
    Ok(ClipboardPayloadRef::Stream {
        stream_id,
        total_len,
    })
}

// ============================================================================
// Service-side: ServiceClipboardHost (Session 0, zero user-disk / Win32 access)
// ============================================================================

struct ServiceRemoteEntry {
    entry: Arc<DelayedEntry>,
    manifest: Arc<OnceCell<Arc<FileSelectionManifest>>>,
}

type FileVerdict = oneshot::Sender<Result<(), ClipboardError>>;

struct ActiveServiceLease {
    opens: HashMap<u64, Option<FileVerdict>>,
    entry_id: u64,
    entry: Arc<DelayedEntry>,
    lease: PasteLease,
}

// Reserve before spawning the open: a cancelled RPC may send its negative
// verdict even while the manifest is still being fetched.
struct ServiceFileOpen {
    host: Arc<ServiceClipboardHost>,
    bridge_id: u64,
    lease_id: u64,
    stream_id: u64,
}

impl Drop for ServiceFileOpen {
    fn drop(&mut self) {
        let mut state = self.host.state.lock().unwrap();
        if state.attached_bridge_id == Some(self.bridge_id)
            && let Some(lease) = state.active_leases.get_mut(&self.lease_id)
        {
            lease.opens.remove(&self.stream_id);
        }
    }
}

struct ServiceClipboardState {
    attached_bridge_id: Option<u64>,
    companion_revision: Option<u64>,
    closed: bool,
    observed: Snapshot,
    remote_entries: HashMap<u64, ServiceRemoteEntry>,
    remote_entry_order: VecDeque<u64>,
    active_leases: HashMap<u64, ActiveServiceLease>,
    on_detach: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl ServiceClipboardState {
    fn new() -> Self {
        Self {
            attached_bridge_id: None,
            companion_revision: None,
            closed: false,
            observed: Snapshot {
                revision: HostRevision(0),
                formats: Vec::new(),
                owned: false,
            },
            remote_entries: HashMap::new(),
            remote_entry_order: VecDeque::new(),
            active_leases: HashMap::new(),
            on_detach: None,
        }
    }

    fn observe(&mut self, revision: u64, formats: Vec<Format>, owned: bool) {
        // A HostRevision is an opaque service-local identity. Keep the
        // companion's raw revision separately so a reused value on another
        // bridge (or another host instance) can never match an old offer.
        static NEXT_REVISION: AtomicU64 = AtomicU64::new(1);
        if self.companion_revision != Some(revision) {
            self.observed.revision = HostRevision(NEXT_REVISION.fetch_add(1, Ordering::Relaxed));
            self.companion_revision = Some(revision);
        }
        self.observed.formats = formats;
        self.observed.owned = owned;
    }

    fn companion_revision(
        &self,
        bridge_id: u64,
        revision: HostRevision,
    ) -> Result<u64, ClipboardError> {
        if self.attached_bridge_id != Some(bridge_id) || self.observed.revision != revision {
            return Err(ClipboardError::SnapshotChanged);
        }
        self.companion_revision.ok_or(ClipboardError::Unavailable)
    }

    fn check_local_source(&self, format: Option<Format>) -> Result<(), ClipboardError> {
        // A marked Win32 clipboard has no advertised formats. Refuse all
        // payload and file pin requests before sending them to Session N.
        if self.observed.owned
            || format.is_some_and(|format| !self.observed.formats.contains(&format))
        {
            return Err(ClipboardError::Gone);
        }
        Ok(())
    }

    fn entry_mut(
        &mut self,
        bridge_id: u64,
        entry_id: u64,
        entry: &Arc<DelayedEntry>,
    ) -> Result<&mut ServiceRemoteEntry, ClipboardError> {
        if self.attached_bridge_id != Some(bridge_id) || self.companion_revision.is_none() {
            return Err(ClipboardError::Unavailable);
        }
        self.remote_entries
            .get_mut(&entry_id)
            .filter(|slot| Arc::ptr_eq(&slot.entry, entry) && !entry.retired().is_cancelled())
            .ok_or(ClipboardError::Gone)
    }
}

/// Service-side [`ClipboardHost`] backed by the active Conn #3 User Companion.
pub(crate) struct ServiceClipboardHost {
    hub: Arc<CollabHub>,
    render_tx: mpsc::Sender<RenderRequest>,
    wake: Arc<Notify>,
    rendered: Arc<dyn Fn(Result<(), ClipboardError>) + Send + Sync>,
    snapshot_tx: watch::Sender<Snapshot>,
    state: Mutex<ServiceClipboardState>,
}

struct PendingServiceInstall<'a> {
    host: &'a ServiceClipboardHost,
    conn: &'a CollabConn,
    entry_id: u64,
    entry: Arc<DelayedEntry>,
    committed: bool,
}

impl Drop for PendingServiceInstall<'_> {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        {
            let mut state = self.host.state.lock().unwrap();
            if state.attached_bridge_id == Some(self.conn.bridge_id())
                && state
                    .remote_entries
                    .get(&self.entry_id)
                    .is_some_and(|slot| Arc::ptr_eq(&slot.entry, &self.entry))
            {
                state.remote_entry_order.retain(|id| *id != self.entry_id);
                if let Some(removed) = state.remote_entries.remove(&self.entry_id) {
                    removed.entry.retire();
                }
            }
        }
        // The RPC may already be on the wire when NativeClipboard cancels
        // this future. Retire after that send even if a concurrent clear
        // already removed the local entry.
        retire_companion_entries(self.conn, vec![self.entry_id]);
    }
}

impl ServiceClipboardHost {
    pub(crate) fn new(
        hub: Arc<CollabHub>,
        render_tx: mpsc::Sender<RenderRequest>,
        wake: Arc<Notify>,
        rendered: Arc<dyn Fn(Result<(), ClipboardError>) + Send + Sync>,
    ) -> (Arc<Self>, watch::Receiver<Snapshot>) {
        let initial = Snapshot {
            revision: HostRevision(0),
            formats: Vec::new(),
            owned: false,
        };
        let (snapshot_tx, snapshot_rx) = watch::channel(initial);
        let host = Arc::new(Self {
            hub,
            render_tx,
            wake,
            rendered,
            snapshot_tx,
            state: Mutex::new(ServiceClipboardState::new()),
        });
        (host, snapshot_rx)
    }

    pub(crate) fn set_on_detach(&self, callback: Arc<dyn Fn() + Send + Sync>) {
        self.state.lock().unwrap().on_detach = Some(callback);
    }

    pub(crate) fn is_attached(&self) -> bool {
        self.active_conn().is_ok()
    }

    fn active_conn(&self) -> Result<(u64, Arc<CollabConn>), ClipboardError> {
        let attachment = self.hub.active().ok_or(ClipboardError::Unavailable)?;
        let conn = attachment.conn;
        let state = self.state.lock().unwrap();
        if state.attached_bridge_id != Some(conn.bridge_id()) || !conn.is_open() {
            return Err(ClipboardError::Unavailable);
        }
        Ok((conn.bridge_id(), conn))
    }

    fn active_revision(
        &self,
        revision: HostRevision,
        local_source: bool,
        format: Option<Format>,
    ) -> Result<(u64, Arc<CollabConn>, u64), ClipboardError> {
        let (bridge_id, conn) = self.active_conn()?;
        let state = self.state.lock().unwrap();
        if state.companion_revision.is_none() {
            return Err(ClipboardError::Unavailable);
        }
        let raw = state.companion_revision(bridge_id, revision)?;
        if local_source {
            state.check_local_source(format)?;
        }
        Ok((bridge_id, conn, raw))
    }

    fn clear_session_state(
        &self,
        expected_bridge_id: Option<u64>,
        keep_attachment: bool,
    ) -> Option<Arc<dyn Fn() + Send + Sync>> {
        let connection = expected_bridge_id
            .is_none()
            .then(|| self.hub.active())
            .flatten();
        let mut state = self.state.lock().unwrap();
        if let Some(expected) = expected_bridge_id
            && state.attached_bridge_id != Some(expected)
        {
            return None;
        }
        if expected_bridge_id.is_none() {
            state.closed = true;
        }
        let bridge_id = state.attached_bridge_id;
        if !keep_attachment {
            state.attached_bridge_id = None;
        }
        state.companion_revision = None;
        state.observed = Snapshot {
            revision: HostRevision(0),
            formats: Vec::new(),
            owned: false,
        };
        let entries: Vec<_> = state.remote_entries.drain().collect();
        state.remote_entry_order.clear();
        let leases: Vec<ActiveServiceLease> = state.active_leases.drain().map(|(_, v)| v).collect();
        let on_detach = state.on_detach.clone();
        self.snapshot_tx.send_replace(state.observed.clone());
        drop(state);

        if let Some(attachment) = connection
            && Some(attachment.bridge_id) == bridge_id
        {
            retire_companion_entries(
                &attachment.conn,
                entries.iter().map(|(entry_id, _)| *entry_id).collect(),
            );
        }
        for lease in leases {
            lease.lease.aborted.cancel();
        }
        for (_, remote) in entries {
            remote.entry.retire();
        }
        on_detach
    }

    fn remove_paste_lease(&self, bridge_id: u64, lease_id: u64) -> Option<ActiveServiceLease> {
        let mut state = self.state.lock().unwrap();
        if state.attached_bridge_id == Some(bridge_id) {
            state.active_leases.remove(&lease_id)
        } else {
            None
        }
    }

    fn watch_paste_lease(
        self: &Arc<Self>,
        conn: &Arc<CollabConn>,
        lease_id: u64,
        lease: PasteLease,
        entry: Arc<DelayedEntry>,
    ) {
        let host = Arc::downgrade(self);
        let conn = conn.clone();
        let clipboard = entry.permit_cancel();
        let files = entry.files_cancel();
        let watch_files = !files.is_cancelled();
        let retired = entry.retired();
        tokio::spawn(async move {
            let failure = tokio::select! {
                biased;
                _ = clipboard.cancelled() => Some(ClipboardError::Denied),
                _ = files.cancelled(), if watch_files => Some(ClipboardError::FilesDenied),
                _ = retired.cancelled() => Some(ClipboardError::Gone),
                _ = lease.activity().expired() => Some(ClipboardError::Gone),
                _ = lease.ended.cancelled() => lease.aborted.is_cancelled().then_some(ClipboardError::Gone),
                _ = conn.cancel_token().cancelled() => Some(ClipboardError::Unavailable),
            };
            if let Some(host) = host.upgrade()
                && let Some(active) = host.remove_paste_lease(conn.bridge_id(), lease_id)
                && let Some(error) = failure
            {
                active.lease.fail(error);
                // Fence bytes already buffered in Session N, even after StreamEnd.
                let _ = conn.send_control_reliable(CollabControl::Extension {
                    req_id: None,
                    kind: ABORT_PASTE.into(),
                    payload_json: serde_json::to_string(&(lease_id, error))
                        .expect("serializable paste failure"),
                });
            }
        });
    }

    async fn render_format(
        &self,
        conn: &CollabConn,
        entry: &Arc<DelayedEntry>,
        format: Format,
    ) -> Result<Vec<u8>, ClipboardError> {
        let (reply, result) = oneshot::channel();
        self.render_tx
            .send(RenderRequest::Format {
                entry: entry.clone(),
                format,
                retained: format == Format::FileSelection,
                deadline: Instant::now() + OPERATION_TIMEOUT,
                reply,
            })
            .await
            .map_err(|_| ClipboardError::Stopped)?;
        let retired = entry.retired();
        tokio::select! {
            biased;
            _ = conn.cancel_token().cancelled() => Err(ClipboardError::Unavailable),
            _ = retired.cancelled() => Err(ClipboardError::Gone),
            reply = result => reply.unwrap_or(Err(ClipboardError::Gone)),
        }
    }

    async fn check_selection(
        &self,
        conn: &CollabConn,
        entry: &Arc<DelayedEntry>,
    ) -> Result<(), ClipboardError> {
        let (reply, result) = oneshot::channel();
        self.render_tx
            .send(RenderRequest::CheckSelection {
                entry: entry.clone(),
                reply,
            })
            .await
            .map_err(|_| ClipboardError::Stopped)?;
        tokio::select! {
            biased;
            _ = conn.cancel_token().cancelled() => Err(ClipboardError::Unavailable),
            reply = result => reply.unwrap_or(Err(ClipboardError::Gone)),
        }
    }

    // Only the initializer gets the original wire bytes. A metadata caller
    // joining another fill must still prove visibility before re-encoding.
    async fn fetch_or_get_manifest(
        &self,
        conn: &CollabConn,
        entry_id: u64,
        entry: &Arc<DelayedEntry>,
    ) -> Result<(Arc<FileSelectionManifest>, Option<Vec<u8>>), ClipboardError> {
        let bridge_id = conn.bridge_id();
        let cache = self
            .state
            .lock()
            .unwrap()
            .entry_mut(bridge_id, entry_id, entry)?
            .manifest
            .clone();
        let mut wire = None;
        let manifest = cache
            .get_or_try_init(|| async {
                let bytes = self
                    .render_format(conn, entry, Format::FileSelection)
                    .await?;
                let decoded = FileSelectionManifest::from_wire(&bytes)?;
                wire = Some(bytes);
                Ok::<_, ClipboardError>(Arc::new(decoded))
            })
            .await?;
        self.state
            .lock()
            .unwrap()
            .entry_mut(bridge_id, entry_id, entry)?;
        Ok((manifest.clone(), wire))
    }
}

impl ClipboardHost for ServiceClipboardHost {
    fn is_available(&self) -> bool {
        self.active_conn().is_ok_and(|(bridge_id, _)| {
            let state = self.state.lock().unwrap();
            state.attached_bridge_id == Some(bridge_id) && state.companion_revision.is_some()
        })
    }

    fn unavailable_reason(&self) -> Option<&'static str> {
        if self.is_available() {
            None
        } else {
            Some(UNAVAILABLE_REASON)
        }
    }

    fn capability(&self) -> ClipboardCapability {
        companion_capability(self.is_available())
    }

    fn observed(&self) -> Snapshot {
        self.state.lock().unwrap().observed.clone()
    }

    fn still_current(&self, revision: HostRevision) -> bool {
        self.active_revision(revision, true, None).is_ok()
    }

    fn formats(&self) -> Vec<Format> {
        // A snapshot reports clipboard contents, not backend support.
        // An empty clipboard is still ready to receive remote formats.
        if self.is_available() {
            COMPANION_FORMATS.to_vec()
        } else {
            Vec::new()
        }
    }

    fn read_if_current(&self, request: SourceRead) -> ClipboardFuture<'_, Vec<u8>> {
        Box::pin(async move {
            let (_, conn, revision) =
                self.active_revision(request.revision, true, Some(request.format))?;
            request.authorize()?;
            let stream_id = conn.next_stream_id();
            let incoming = conn
                .register_incoming_stream(
                    stream_id,
                    BinaryChannelKind::ClipboardChunk,
                    ClipboardChunkSubkind::CompanionToService as u8,
                )
                .map_err(ipc_err_to_clipboard)?;
            let format = request.format;
            let call_fut = conn.call(
                move |req_id| CollabControl::ClipboardReadRequest {
                    req_id,
                    revision,
                    format,
                    stream_id,
                },
                OPERATION_TIMEOUT,
            );
            let reply = tokio::select! {
                biased;
                _ = request.cancel.cancelled() => return Err(ClipboardError::Gone),
                res = call_fut => res.map_err(ipc_err_to_clipboard)?,
            };
            let payload = match reply {
                CollabControl::ClipboardReadResponse { result, .. } => result?,
                _ => return Err(ClipboardError::Protocol),
            };
            let max_len = format_payload_limit(request.format);
            let data = match payload {
                ClipboardPayloadRef::Inline { data } => {
                    drop(incoming);
                    if data.len() > max_len {
                        return Err(ClipboardError::RepresentationTooLarge);
                    }
                    Ok(data)
                }
                ClipboardPayloadRef::Stream {
                    stream_id: reply_stream,
                    total_len,
                } => {
                    if reply_stream != stream_id {
                        return Err(ClipboardError::Protocol);
                    }
                    tokio::select! {
                        biased;
                        _ = request.cancel.cancelled() => Err(ClipboardError::Gone),
                        res = read_full_incoming_stream(incoming, total_len, max_len) => res,
                    }
                }
            }?;
            self.active_revision(request.revision, true, Some(request.format))?;
            request.authorize()?;
            Ok(data)
        })
    }

    fn pin_file_selection(
        &self,
        revision: HostRevision,
    ) -> ClipboardFuture<'_, Arc<dyn PinnedFileSelection>> {
        Box::pin(async move {
            let (bridge_id, conn, raw_revision) =
                self.active_revision(revision, true, Some(Format::FileSelection))?;
            let mut pending = PendingPin {
                conn: &conn,
                request: None,
            };
            let reply = conn
                .call(
                    |req_id| {
                        pending.request = Some(req_id);
                        CollabControl::ClipboardPinFilesRequest {
                            req_id,
                            revision: raw_revision,
                        }
                    },
                    OPERATION_TIMEOUT,
                )
                .await
                .map_err(ipc_err_to_clipboard)?;
            let (selection_id, manifest) = match reply {
                CollabControl::ClipboardPinFilesResponse { result, .. } => result?,
                _ => return Err(ClipboardError::Protocol),
            };
            let pinned = Arc::new(ServicePinnedFileSelection {
                hub: self.hub.clone(),
                bridge_id,
                selection_id,
                manifest,
            });
            // From here the returned selection owns cleanup, including validation failure.
            pending.request = None;
            pinned.manifest.validate()?;
            self.active_revision(revision, true, Some(Format::FileSelection))?;
            Ok(pinned as Arc<dyn PinnedFileSelection>)
        })
    }

    fn install_delayed(
        &self,
        entry: Arc<DelayedEntry>,
        expected: HostRevision,
        formats: Vec<Format>,
    ) -> ClipboardFuture<'_, ()> {
        Box::pin(async move {
            let (bridge_id, conn, raw_revision) = self.active_revision(expected, false, None)?;
            let (entry_id, evicted) = {
                let mut state = self.state.lock().unwrap();
                state.companion_revision(bridge_id, expected)?;
                let id = conn.next_clipboard_id();
                let mut evicted_ids = Vec::new();
                while state.remote_entry_order.len() >= MAX_RETAINED_SERVICE_ENTRIES {
                    let candidate = state
                        .remote_entry_order
                        .iter()
                        .position(|id| {
                            !state
                                .active_leases
                                .values()
                                .any(|lease| lease.entry_id == *id)
                        })
                        .ok_or(ClipboardError::Busy)?;
                    if let Some(oldest) = state.remote_entry_order.remove(candidate)
                        && let Some(evicted) = state.remote_entries.remove(&oldest)
                    {
                        evicted.entry.retire();
                        evicted_ids.push(oldest);
                    }
                }
                state.remote_entries.insert(
                    id,
                    ServiceRemoteEntry {
                        entry: entry.clone(),
                        manifest: Arc::new(OnceCell::new()),
                    },
                );
                state.remote_entry_order.push_back(id);
                (id, evicted_ids)
            };
            let mut pending = PendingServiceInstall {
                host: self,
                conn: &conn,
                entry_id,
                entry: entry.clone(),
                committed: false,
            };
            retire_companion_entries(&conn, evicted);
            let reply = conn
                .call(
                    move |req_id| CollabControl::ClipboardInstallDelayedRequest {
                        req_id,
                        entry_id,
                        expected_revision: raw_revision,
                        formats,
                        file_manifest: None,
                    },
                    OPERATION_TIMEOUT,
                )
                .await;
            match reply {
                Ok(CollabControl::ClipboardInstallDelayedResponse { result: Ok(()), .. }) => {
                    self.state
                        .lock()
                        .unwrap()
                        .entry_mut(bridge_id, entry_id, &entry)?;
                    pending.committed = true;
                    Ok(())
                }
                Ok(CollabControl::ClipboardInstallDelayedResponse {
                    result: Err(err), ..
                }) => Err(err),
                Ok(_) => Err(ClipboardError::Protocol),
                Err(err) => Err(ipc_err_to_clipboard(err)),
            }
        })
    }

    fn clear_retired(&self) {
        let connection = self.active_conn().ok();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut retired = Vec::new();
        state.remote_entries.retain(|&id, item| {
            let live = !item.entry.retired().is_cancelled();
            if !live {
                retired.push(id);
            }
            live
        });
        let mut order = std::mem::take(&mut state.remote_entry_order);
        order.retain(|id| state.remote_entries.contains_key(id));
        state.remote_entry_order = order;
        let bridge_id = state.attached_bridge_id;
        drop(state);
        if let Some((id, conn)) = connection
            && Some(id) == bridge_id
        {
            retire_companion_entries(&conn, retired);
            let _ = conn.send_control_reliable(CollabControl::ClipboardClearRetired);
        }
    }

    fn close(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            self.clear_session_state(None, false);
            self.hub.unregister_handler(self);
        })
    }
}

impl CollabSubsystemHandler for ServiceClipboardHost {
    fn capabilities(&self) -> &'static [&'static str] {
        &[CAP_CLIPBOARD_V1]
    }

    fn on_attach(&self, attachment: &CollabAttachment) {
        let baseline = self.hub.clipboard_snapshot(attachment.bridge_id);
        let mut state = self.state.lock().unwrap();
        if state.closed
            || !attachment
                .conn
                .capabilities()
                .iter()
                .any(|cap| cap == CAP_CLIPBOARD_V1)
        {
            return;
        }
        if state.attached_bridge_id != Some(attachment.bridge_id) {
            state.companion_revision = None;
            state.attached_bridge_id = Some(attachment.bridge_id);
        }
        if let Some(CollabControl::ClipboardSnapshot {
            revision,
            formats,
            owned,
        }) = baseline
        {
            if state.companion_revision.is_some() {
                // A readiness refresh follows live delivery of this baseline.
                return;
            }
            state.observe(revision, formats, owned);
        }
        let ready = state.companion_revision.is_some();
        self.snapshot_tx.send_replace(state.observed.clone());
        drop(state);
        if ready {
            self.wake.notify_one();
        }
    }

    fn on_detach(&self, bridge_id: u64, _reason: &str) {
        if let Some(on_detach) = self.clear_session_state(Some(bridge_id), false) {
            on_detach();
        }
    }

    fn handle_message(
        self: Arc<Self>,
        bridge_id: u64,
        conn: &Arc<CollabConn>,
        message: &CollabControl,
    ) -> bool {
        if self.state.lock().unwrap().closed {
            return false;
        }
        match message {
            CollabControl::ClipboardUnavailable => {
                let was_ready = self.state.lock().unwrap().companion_revision.is_some();
                if was_ready
                    && let Some(on_detach) = self.clear_session_state(Some(bridge_id), true)
                {
                    on_detach();
                }
                true
            }
            CollabControl::ClipboardSnapshot {
                revision,
                formats,
                owned,
            } => {
                let mut state = self.state.lock().unwrap();
                if state.attached_bridge_id != Some(bridge_id) {
                    return true;
                }
                let attached = state.companion_revision.is_none();
                state.observe(*revision, formats.clone(), *owned);
                self.snapshot_tx.send_replace(state.observed.clone());
                drop(state);
                if attached {
                    self.wake.notify_one();
                }
                true
            }
            CollabControl::ClipboardRenderOutcome { ok, error } => {
                if self.state.lock().unwrap().attached_bridge_id == Some(bridge_id) {
                    let outcome = if *ok {
                        Ok(())
                    } else {
                        Err(error.unwrap_or(ClipboardError::Write))
                    };
                    (self.rendered)(outcome);
                }
                true
            }
            CollabControl::ClipboardRenderFormatRequest {
                req_id,
                entry_id,
                format,
                stream_id,
            } => {
                let req_id = *req_id;
                let entry_id = *entry_id;
                let format = *format;
                let stream_id = *stream_id;
                let conn = Arc::clone(conn);
                let entry = {
                    let state = self.state.lock().unwrap();
                    if state.attached_bridge_id != Some(bridge_id) {
                        None
                    } else {
                        state.remote_entries.get(&entry_id).map(|e| e.entry.clone())
                    }
                };
                let Some(entry) = entry else {
                    let _ =
                        conn.send_control_reliable(CollabControl::ClipboardRenderFormatResponse {
                            req_id,
                            result: Err(ClipboardError::Gone),
                        });
                    return true;
                };
                let this = self.clone();
                tokio::spawn(async move {
                    let result = async {
                        let bytes = if format == Format::FileSelection {
                            let (manifest, wire) =
                                this.fetch_or_get_manifest(&conn, entry_id, &entry).await?;
                            match wire {
                                Some(bytes) => bytes,
                                None => {
                                    this.check_selection(&conn, &entry).await?;
                                    manifest.to_wire()?
                                }
                            }
                        } else {
                            this.render_format(&conn, &entry, format).await?
                        };
                        this.state
                            .lock()
                            .unwrap()
                            .entry_mut(bridge_id, entry_id, &entry)?;
                        send_payload_bytes(
                            &conn,
                            bytes,
                            stream_id,
                            ClipboardChunkSubkind::RemoteToCompanion,
                        )
                        .await
                    }
                    .await;
                    let _ = conn
                        .send_control(CollabControl::ClipboardRenderFormatResponse {
                            req_id,
                            result,
                        })
                        .await;
                });
                true
            }
            CollabControl::ClipboardCheckSelectionRequest { req_id, entry_id } => {
                let req_id = *req_id;
                let entry_id = *entry_id;
                let conn = Arc::clone(conn);
                let entry = {
                    let state = self.state.lock().unwrap();
                    if state.attached_bridge_id != Some(bridge_id) {
                        None
                    } else {
                        state.remote_entries.get(&entry_id).map(|e| e.entry.clone())
                    }
                };
                let Some(entry) = entry else {
                    let _ = conn.send_control_reliable(
                        CollabControl::ClipboardCheckSelectionResponse {
                            req_id,
                            result: Err(ClipboardError::Gone),
                        },
                    );
                    return true;
                };
                let this = self.clone();
                tokio::spawn(async move {
                    let result = this.check_selection(&conn, &entry).await;
                    let result = result.and_then(|()| {
                        this.state
                            .lock()
                            .unwrap()
                            .entry_mut(bridge_id, entry_id, &entry)?;
                        Ok(())
                    });
                    let _ = conn
                        .send_control(CollabControl::ClipboardCheckSelectionResponse {
                            req_id,
                            result,
                        })
                        .await;
                });
                true
            }
            CollabControl::ClipboardBeginPasteRequest {
                req_id,
                entry_id,
                format: _,
            } => {
                let req_id = *req_id;
                let entry_id = *entry_id;
                let conn = Arc::clone(conn);
                let entry = {
                    let state = self.state.lock().unwrap();
                    if state.attached_bridge_id != Some(bridge_id) {
                        None
                    } else {
                        state.remote_entries.get(&entry_id).map(|e| e.entry.clone())
                    }
                };
                let Some(entry) = entry else {
                    let _ =
                        conn.send_control_reliable(CollabControl::ClipboardBeginPasteResponse {
                            req_id,
                            result: Err(ClipboardError::Gone),
                        });
                    return true;
                };
                let this = self.clone();
                tokio::spawn(async move {
                    let lease = PasteLease::new();
                    let (reply_tx, reply_rx) = oneshot::channel();
                    if this
                        .render_tx
                        .send(RenderRequest::BeginPaste {
                            entry: entry.clone(),
                            lease: lease.clone(),
                            reply: reply_tx,
                        })
                        .await
                        .is_err()
                    {
                        let _ = conn
                            .send_control(CollabControl::ClipboardBeginPasteResponse {
                                req_id,
                                result: Err(ClipboardError::Stopped),
                            })
                            .await;
                        return;
                    }
                    let res = tokio::select! {
                        biased;
                        _ = conn.cancel_token().cancelled() => Err(ClipboardError::Unavailable),
                        res = reply_rx => res.unwrap_or(Err(ClipboardError::Gone)),
                    };
                    let result = match res {
                        Ok(()) if !lease.ended.is_cancelled() => {
                            let mut state = this.state.lock().unwrap();
                            if let Err(error) = state.entry_mut(bridge_id, entry_id, &entry) {
                                lease.aborted.cancel();
                                Err(error)
                            } else {
                                let lease_id = conn.next_clipboard_id();
                                state.active_leases.insert(
                                    lease_id,
                                    ActiveServiceLease {
                                        opens: HashMap::new(),
                                        entry_id,
                                        entry: entry.clone(),
                                        lease: lease.clone(),
                                    },
                                );
                                drop(state);
                                this.watch_paste_lease(&conn, lease_id, lease, entry.clone());
                                Ok(lease_id)
                            }
                        }
                        Ok(()) => Err(ClipboardError::Gone),
                        Err(err) => {
                            lease.aborted.cancel();
                            Err(err)
                        }
                    };
                    let _ = conn
                        .send_control(CollabControl::ClipboardBeginPasteResponse { req_id, result })
                        .await;
                });
                true
            }
            CollabControl::ClipboardVirtualFileOpenRequest {
                req_id,
                lease_id,
                file_index,
                offset,
                stream_id,
            } => {
                let req_id = *req_id;
                let lease_id = *lease_id;
                let file_index = *file_index;
                let offset = *offset;
                let stream_id = *stream_id;
                let conn = Arc::clone(conn);
                let (verdict, mut consumer) = oneshot::channel();
                let lease_info = {
                    let mut state = self.state.lock().unwrap();
                    if state.attached_bridge_id != Some(bridge_id) {
                        None
                    } else {
                        state
                            .active_leases
                            .get_mut(&lease_id)
                            .filter(|active| !active.opens.contains_key(&stream_id))
                            .map(|active| {
                                active.opens.insert(stream_id, Some(verdict));
                                (active.entry_id, active.entry.clone(), active.lease.clone())
                            })
                    }
                };
                let Some((entry_id, entry, lease)) = lease_info else {
                    let _ = conn.send_control_reliable(
                        CollabControl::ClipboardVirtualFileOpenResponse {
                            req_id,
                            result: Err(ClipboardError::Gone),
                        },
                    );
                    return true;
                };
                let open = ServiceFileOpen {
                    host: self.clone(),
                    bridge_id,
                    lease_id,
                    stream_id,
                };
                tokio::spawn(async move {
                    let this = &open.host;
                    let manifest = match tokio::select! {
                        biased;
                        _ = &mut consumer => return,
                        result = this.fetch_or_get_manifest(&conn, entry_id, &entry) => result,
                    } {
                        Ok((manifest, _)) => manifest,
                        Err(err) => {
                            let _ = conn
                                .send_control(CollabControl::ClipboardVirtualFileOpenResponse {
                                    req_id,
                                    result: Err(err),
                                })
                                .await;
                            return;
                        }
                    };
                    let Some(file_entry) = manifest.entries.get(file_index as usize) else {
                        let _ = conn
                            .send_control(CollabControl::ClipboardVirtualFileOpenResponse {
                                req_id,
                                result: Err(ClipboardError::Protocol),
                            })
                            .await;
                        return;
                    };
                    if file_entry.directory || offset > file_entry.size {
                        let _ = conn
                            .send_control(CollabControl::ClipboardVirtualFileOpenResponse {
                                req_id,
                                result: Err(ClipboardError::Protocol),
                            })
                            .await;
                        return;
                    }
                    let file_size = file_entry.size;
                    let access = match entry.start_file(Some(&lease)) {
                        Ok(access) => Arc::new(access),
                        Err(err) => {
                            let _ = conn
                                .send_control(CollabControl::ClipboardVirtualFileOpenResponse {
                                    req_id,
                                    result: Err(err),
                                })
                                .await;
                            return;
                        }
                    };
                    let outgoing = match conn.open_outgoing_stream(
                        stream_id,
                        BinaryChannelKind::ClipboardChunk,
                        ClipboardChunkSubkind::RemoteToCompanion as u8,
                    ) {
                        Ok(s) => s,
                        Err(err) => {
                            let _ = conn
                                .send_control(CollabControl::ClipboardVirtualFileOpenResponse {
                                    req_id,
                                    result: Err(ipc_err_to_clipboard(err)),
                                })
                                .await;
                            return;
                        }
                    };
                    let (chunks_tx, mut chunks_rx) = mpsc::channel::<FileChunk>(8);
                    let stream_cancel = conn.cancel_token().child_token();
                    let (mut verified_tx, verified_rx) = oneshot::channel();
                    let dispatch = this.render_tx.send(RenderRequest::FileStream {
                        access: access.clone(),
                        index: file_index,
                        expected_size: file_size,
                        chunks: chunks_tx,
                        cancel: stream_cancel.clone(),
                        verified: verified_rx,
                    });
                    if tokio::select! {
                        biased;
                        _ = &mut consumer => return,
                        result = dispatch => result.is_err(),
                    } {
                        let _ = outgoing.finish_err("clipboard relay stopped").await;
                        let _ = conn
                            .send_control(CollabControl::ClipboardVirtualFileOpenResponse {
                                req_id,
                                result: Err(ClipboardError::Stopped),
                            })
                            .await;
                        return;
                    }
                    // StreamEnd lets the companion validate the wire. Only the
                    // downstream reader can attest to consuming the bytes.
                    let settle = async {
                        if conn
                            .send_control(CollabControl::ClipboardVirtualFileOpenResponse {
                                req_id,
                                result: Ok(file_size),
                            })
                            .await
                            .is_err()
                        {
                            return false;
                        }
                        let mut seen = 0u64;
                        let mut sent_eof = false;
                        let pump = async {
                            while let Some(chunk) = chunks_rx.recv().await {
                                match chunk {
                                    FileChunk::Data(data) => {
                                        let chunk_start = seen;
                                        let chunk_end = seen
                                            .checked_add(data.len() as u64)
                                            .filter(|end| *end <= file_size)
                                            .ok_or_else(|| {
                                                "clipboard file exceeds its declared size"
                                                    .to_owned()
                                            })?;
                                        seen = chunk_end;
                                        if chunk_end <= offset {
                                            continue;
                                        }
                                        let slice_start =
                                            offset.saturating_sub(chunk_start) as usize;
                                        let mut pos = slice_start;
                                        let mut wire_offset = chunk_start + slice_start as u64;
                                        while pos < data.len() {
                                            let end =
                                                (pos + COLLAB_CHUNK_MAX_PAYLOAD).min(data.len());
                                            outgoing
                                                .send_chunk(wire_offset, &data[pos..end])
                                                .await
                                                .map_err(|e| e.to_string())?;
                                            wire_offset += (end - pos) as u64;
                                            pos = end;
                                        }
                                    }
                                    FileChunk::Eof => {
                                        sent_eof = true;
                                        break;
                                    }
                                }
                            }
                            if !sent_eof {
                                let err = access
                                    .check()
                                    .err()
                                    .unwrap_or(ClipboardError::SourceUnavailable);
                                return Err(err.to_string());
                            }
                            if seen != file_size {
                                return Err(
                                    "clipboard file ended before its declared size".to_owned()
                                );
                            }
                            access.check().map_err(|err| err.to_string())?;
                            Ok(())
                        };
                        let pump_result: Result<(), String> = tokio::select! {
                            biased;
                            _ = conn.cancel_token().cancelled() => return false,
                            _ = &mut consumer => Err(ClipboardError::Stopped.to_string()),
                            error = access.interrupted() => Err(error.to_string()),
                            _ = verified_tx.closed() => Err(access.check().err().unwrap_or(ClipboardError::SourceUnavailable).to_string()),
                            result = pump => result,
                        };
                        if let Err(error) = pump_result {
                            let _ = outgoing.finish_err(error).await;
                            return false;
                        }
                        if outgoing.finish_ok().await.is_err() {
                            return false;
                        }
                        tokio::select! {
                            biased;
                            _ = conn.cancel_token().cancelled() => false,
                            _ = access.interrupted() => false,
                            _ = verified_tx.closed() => false,
                            result = consumer => matches!(result, Ok(Ok(()))),
                        }
                    };
                    if !settle.await || !matches!(access.apply(|| verified_tx.send(())), Ok(Ok(())))
                    {
                        stream_cancel.cancel();
                    }
                });
                true
            }
            CollabControl::ClipboardVirtualFileResult {
                lease_id,
                stream_id,
                result,
            } => {
                let mut state = self.state.lock().unwrap();
                if state.attached_bridge_id == Some(bridge_id)
                    && let Some(active) = state.active_leases.get_mut(lease_id)
                    && let Some(verdict) = active.opens.get_mut(stream_id).and_then(Option::take)
                {
                    let _ = verdict.send(*result);
                }
                true
            }
            CollabControl::ClipboardPasteLeaseRelease { lease_id } => {
                let removed = self.remove_paste_lease(bridge_id, *lease_id);
                if let Some(active) = removed {
                    active.lease.ended.cancel();
                }
                true
            }
            _ => false,
        }
    }
}

struct PendingPin<'a> {
    conn: &'a CollabConn,
    request: Option<u64>,
}

impl Drop for PendingPin<'_> {
    fn drop(&mut self) {
        if let Some(request) = self.request {
            self.conn.send_control_reliable(CollabControl::Extension {
                req_id: None,
                kind: CANCEL_PIN.into(),
                payload_json: request.to_string(),
            });
        }
    }
}

struct ServicePinnedFileSelection {
    hub: Arc<CollabHub>,
    bridge_id: u64,
    selection_id: u64,
    manifest: FileSelectionManifest,
}

impl ServicePinnedFileSelection {
    fn connection(&self) -> Result<Arc<CollabConn>, ClipboardError> {
        let attachment = self.hub.active().ok_or(ClipboardError::Unavailable)?;
        if attachment.bridge_id != self.bridge_id
            || self.hub.clipboard_snapshot(self.bridge_id).is_none()
        {
            return Err(ClipboardError::Unavailable);
        }
        Ok(attachment.conn)
    }
}

impl Drop for ServicePinnedFileSelection {
    fn drop(&mut self) {
        if let Some(attachment) = self.hub.active()
            && attachment.bridge_id == self.bridge_id
        {
            let _ = attachment
                .conn
                .send_control_reliable(CollabControl::ClipboardUnpinFiles {
                    selection_id: self.selection_id,
                });
        }
    }
}

impl PinnedFileSelection for ServicePinnedFileSelection {
    fn manifest(&self) -> ClipboardFuture<'_, FileSelectionManifest> {
        Box::pin(async move {
            self.connection()?;
            Ok(self.manifest.clone())
        })
    }

    fn open_stream(
        &self,
        index: u32,
        offset: u64,
    ) -> ClipboardFuture<'_, Box<dyn ClipboardLocalFileStream>> {
        Box::pin(async move {
            let conn = self.connection()?;
            let stream_id = conn.next_stream_id();
            let incoming = conn
                .register_incoming_stream(
                    stream_id,
                    BinaryChannelKind::ClipboardChunk,
                    ClipboardChunkSubkind::CompanionToService as u8,
                )
                .map_err(ipc_err_to_clipboard)?;
            let selection_id = self.selection_id;
            let reply = conn
                .call(
                    move |req_id| CollabControl::ClipboardPinnedFileStreamOpen {
                        req_id,
                        selection_id,
                        file_index: index,
                        offset,
                        stream_id,
                    },
                    OPERATION_TIMEOUT,
                )
                .await
                .map_err(ipc_err_to_clipboard)?;
            let size = match reply {
                CollabControl::ClipboardPinnedFileStreamOpenResponse { result, .. } => result?,
                _ => return Err(ClipboardError::Protocol),
            };
            let reader = ClipboardChunkReader::new(incoming, offset, size)?;
            self.connection()?;
            Ok(Box::new(reader) as Box<dyn ClipboardLocalFileStream>)
        })
    }
}

impl ClipboardLocalFileStream for ClipboardChunkReader {
    fn size(&self) -> u64 {
        self.end
    }

    fn next_chunk(&mut self) -> ClipboardFuture<'_, Option<Bytes>> {
        Box::pin(async move {
            self.read_chunk()
                .await
                .map(|chunk| chunk.map(Bytes::from))
                .map_err(ClipboardChunkError::into_clipboard)
        })
    }
}

// ============================================================================
// Companion-side: sequential paste stream and public seekable reader
// ============================================================================

/// One open of a lease-backed file. Offsets describe the wire, not Explorer's cursor.
pub(super) struct PasteFileStream {
    reader: ClipboardChunkReader,
    completion: ConsumerCompletion,
    ended: bool,
}

struct ConsumerCompletion {
    conn: Arc<CollabConn>,
    lease_id: u64,
    stream_id: Option<u64>,
}

impl ConsumerCompletion {
    fn send(&mut self, result: Result<(), ClipboardError>) {
        if let Some(stream_id) = self.stream_id.take() {
            self.conn
                .send_control_reliable(CollabControl::ClipboardVirtualFileResult {
                    lease_id: self.lease_id,
                    stream_id,
                    result,
                });
        }
    }
}

impl Drop for ConsumerCompletion {
    fn drop(&mut self) {
        self.send(Err(ClipboardError::Stopped));
    }
}

impl PasteFileStream {
    #[cfg(test)]
    pub(super) fn stream_id(&self) -> u64 {
        self.completion.stream_id.unwrap()
    }

    fn size(&self) -> u64 {
        self.reader.end
    }

    pub(super) async fn next_chunk(&mut self) -> std::io::Result<Option<Vec<u8>>> {
        if self.ended {
            return Ok(None);
        }
        let result = self.reader.read_chunk().await;
        match &result {
            Ok(None) => self.ended = true,
            Err(error) => self.completion.send(Err(error.into_clipboard())),
            Ok(Some(_)) => {}
        }
        result.map_err(ClipboardChunkError::into_io)
    }

    pub(super) fn complete(&mut self, result: Result<(), ClipboardError>) {
        self.completion.send(result.and(if self.ended {
            Ok(())
        } else {
            Err(ClipboardError::Protocol)
        }));
    }
}

/// Companion-side virtual file reader over Conn #3 (`ClipboardChunk`).
///
/// The OLE render queue consumes the sequential paste stream directly.
/// Callers of this seekable interface keep the following behavior:
/// - Sequential reads stream directly over Conn #3 with **zero `%TEMP%` spool**.
/// - Forward seeks reopen the stream at the target offset with **zero `%TEMP%` spool**.
/// - Backward seeks lazily materialize a `%TEMP%` spool file and clean it up on [`Drop`].
pub struct ClipboardFileReader {
    conn: Arc<CollabConn>,
    lease_id: u64,
    file_index: u32,
    size: u64,
    cursor: u64,
    stream: Option<PasteFileStream>,
    buffered: Bytes,
    spool: Option<SpoolFile>,
}

impl ClipboardFileReader {
    pub async fn open(
        conn: Arc<CollabConn>,
        lease_id: u64,
        file_index: u32,
        offset: u64,
    ) -> Result<Self, ClipboardError> {
        let stream = open_remote_vfile_stream(&conn, lease_id, file_index, offset).await?;
        Ok(Self {
            conn,
            lease_id,
            file_index,
            size: stream.size(),
            cursor: offset,
            stream: Some(stream),
            buffered: Bytes::new(),
            spool: None,
        })
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn position(&self) -> u64 {
        self.cursor
    }

    /// Returns `Some(path)` only if a backward seek triggered lazy `%TEMP%` spooling.
    pub fn spooled_path(&self) -> Option<&Path> {
        self.spool.as_ref().and_then(SpoolFile::path)
    }

    pub async fn seek(&mut self, pos: u64) -> Result<u64, ClipboardError> {
        if pos > self.size {
            return Err(ClipboardError::Protocol);
        }
        if self.spool.is_some() {
            self.cursor = pos;
            return Ok(pos);
        }
        if pos == self.cursor {
            return Ok(pos);
        }
        if pos > self.cursor {
            // Forward seek stays zero-spool by reopening stream at `pos`.
            let skip = pos - self.cursor;
            if skip <= self.buffered.len() as u64 {
                self.buffered.advance(skip as usize);
                self.cursor = pos;
                return Ok(pos);
            }
            let stream =
                open_remote_vfile_stream(&self.conn, self.lease_id, self.file_index, pos).await?;
            if stream.size() != self.size {
                return Err(ClipboardError::Protocol);
            }
            self.buffered.clear();
            self.stream = Some(stream);
            self.cursor = pos;
            return Ok(pos);
        }
        // Backward seek: lazily allocate %TEMP% spool and reopen stream from offset 0.
        let stream =
            open_remote_vfile_stream(&self.conn, self.lease_id, self.file_index, 0).await?;
        if stream.size() != self.size {
            return Err(ClipboardError::Protocol);
        }
        let spool = SpoolFile::create_temp().map_err(|_| ClipboardError::Write)?;
        self.buffered.clear();
        self.spool = Some(spool);
        self.stream = Some(stream);
        self.cursor = pos;
        Ok(pos)
    }

    /// Reads the next bytes, reporting `UnexpectedEof` for a truncated stream,
    /// `InvalidData` for a noncontiguous or out-of-range chunk, and `FileTooLarge`
    /// when a rewind exceeds the spool budget. After the advertised bytes have
    /// been read, the next read confirms stream termination.
    pub async fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.cursor >= self.size {
            // Seeking to the end of a partially populated spool is still an
            // ordinary EOF. Otherwise confirm the source ended successfully
            // and did not send data beyond its advertised length.
            if self
                .spool
                .as_ref()
                .is_some_and(|spool| spool.written_len() < self.size)
            {
                return Ok(0);
            }
            if let Some(stream) = self.stream.as_mut() {
                // At this offset next_chunk accepts only a successful end record.
                let end = stream.next_chunk().await?;
                debug_assert!(end.is_none());
                stream.complete(Ok(()));
                self.stream = None;
            }
            return Ok(0);
        }
        let max_want = (self.size - self.cursor).min(buf.len() as u64) as usize;
        if let Some(spool) = self.spool.as_mut() {
            let need_end = self.cursor + max_want as u64;
            while spool.written_len() < need_end {
                let stream = self.stream.as_mut().ok_or_else(unexpected_vfile_eof)?;
                match stream.next_chunk().await? {
                    Some(chunk) => {
                        if let Err(error) = spool.append(&chunk) {
                            drop(self.spool.take());
                            self.stream = None;
                            return Err(if error.kind() == std::io::ErrorKind::FileTooLarge {
                                error
                            } else {
                                clipboard_io_error(ClipboardError::Write)
                            });
                        }
                    }
                    None => {
                        self.stream = None;
                        return Err(unexpected_vfile_eof());
                    }
                }
            }
            let n = spool
                .read_at(self.cursor, &mut buf[..max_want])
                .map_err(|_| clipboard_io_error(ClipboardError::Read))?;
            if n == 0 {
                return Err(unexpected_vfile_eof());
            }
            self.cursor += n as u64;
            return Ok(n);
        }

        if self.buffered.is_empty() {
            let stream = self.stream.as_mut().ok_or_else(unexpected_vfile_eof)?;
            let Some(chunk) = stream.next_chunk().await? else {
                return Err(unexpected_vfile_eof());
            };
            self.buffered = Bytes::from(chunk);
        }

        let take = self.buffered.len().min(max_want);
        buf[..take].copy_from_slice(&self.buffered.split_to(take));
        self.cursor += take as u64;
        Ok(take)
    }

    /// Reads the remaining advertised bytes, propagating the same errors as `read`.
    pub async fn read_all(&mut self) -> std::io::Result<Vec<u8>> {
        let remaining = self.size.saturating_sub(self.cursor) as usize;
        let mut out = Vec::with_capacity(remaining);
        let mut scratch = vec![0u8; 64 * 1024];
        loop {
            let n = self.read(&mut scratch).await?;
            if n == 0 {
                break;
            }
            out.extend_from_slice(&scratch[..n]);
        }
        Ok(out)
    }
}

fn clipboard_io_error(error: ClipboardError) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::Other, error)
}

fn unexpected_vfile_eof() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::UnexpectedEof,
        "clipboard file ended before its declared size",
    )
}

#[cfg(any(windows, test))]
fn vfile_io_to_clipboard(error: std::io::Error) -> ClipboardError {
    if let Some(error) = error
        .get_ref()
        .and_then(|source| source.downcast_ref::<ClipboardError>())
    {
        return *error;
    }
    match error.kind() {
        std::io::ErrorKind::UnexpectedEof => ClipboardError::SourceUnavailable,
        std::io::ErrorKind::InvalidData => ClipboardError::Protocol,
        _ => ClipboardError::Read,
    }
}

async fn open_remote_vfile_stream(
    conn: &Arc<CollabConn>,
    lease_id: u64,
    file_index: u32,
    offset: u64,
) -> Result<PasteFileStream, ClipboardError> {
    let stream_id = conn.next_stream_id();
    let incoming = conn
        .register_incoming_stream(
            stream_id,
            BinaryChannelKind::ClipboardChunk,
            ClipboardChunkSubkind::RemoteToCompanion as u8,
        )
        .map_err(ipc_err_to_clipboard)?;
    let completion = ConsumerCompletion {
        conn: conn.clone(),
        lease_id,
        stream_id: Some(stream_id),
    };
    let reply = conn
        .call(
            move |req_id| CollabControl::ClipboardVirtualFileOpenRequest {
                req_id,
                lease_id,
                file_index,
                offset,
                stream_id,
            },
            RPC_TIMEOUT,
        )
        .await
        .map_err(ipc_err_to_clipboard)?;
    let size = match reply {
        CollabControl::ClipboardVirtualFileOpenResponse { result, .. } => result?,
        _ => return Err(ClipboardError::Protocol),
    };
    Ok(PasteFileStream {
        reader: ClipboardChunkReader::new(incoming, offset, size)?,
        completion,
        ended: false,
    })
}

// ============================================================================
// Companion-side: CompanionRemoteClipboardBridge & CompanionClipboardRunner
// ============================================================================

/// RAII handle for an active Service-side remote clipboard paste lease.
pub struct CompanionPasteLease {
    conn: Arc<CollabConn>,
    lease_id: u64,
}

impl CompanionPasteLease {
    #[cfg(any(windows, test))]
    pub(super) async fn open_file(&self, index: u32) -> Result<PasteFileStream, ClipboardError> {
        open_remote_vfile_stream(&self.conn, self.lease_id, index, 0).await
    }

    pub fn lease_id(&self) -> u64 {
        self.lease_id
    }
}

impl Drop for CompanionPasteLease {
    fn drop(&mut self) {
        let _ = self
            .conn
            .send_control_reliable(CollabControl::ClipboardPasteLeaseRelease {
                lease_id: self.lease_id,
            });
    }
}

/// Companion-side RPC client for pulling delayed remote clipboard content and
/// virtual file streams from the Session 0 Service over Conn #3.
#[derive(Clone)]
pub struct CompanionRemoteClipboardBridge {
    conn: Arc<CollabConn>,
}

impl CompanionRemoteClipboardBridge {
    pub fn new(conn: Arc<CollabConn>) -> Self {
        Self { conn }
    }

    pub async fn render_format(
        &self,
        entry_id: u64,
        format: Format,
    ) -> Result<Vec<u8>, ClipboardError> {
        let stream_id = self.conn.next_stream_id();
        let incoming = self
            .conn
            .register_incoming_stream(
                stream_id,
                BinaryChannelKind::ClipboardChunk,
                ClipboardChunkSubkind::RemoteToCompanion as u8,
            )
            .map_err(ipc_err_to_clipboard)?;
        let reply = self
            .conn
            .call(
                move |req_id| CollabControl::ClipboardRenderFormatRequest {
                    req_id,
                    entry_id,
                    format,
                    stream_id,
                },
                RPC_TIMEOUT,
            )
            .await
            .map_err(ipc_err_to_clipboard)?;
        let payload = match reply {
            CollabControl::ClipboardRenderFormatResponse { result, .. } => result?,
            _ => return Err(ClipboardError::Protocol),
        };
        let max_len = format_payload_limit(format);
        match payload {
            ClipboardPayloadRef::Inline { data } => {
                drop(incoming);
                if data.len() > max_len {
                    return Err(ClipboardError::RepresentationTooLarge);
                }
                Ok(data)
            }
            ClipboardPayloadRef::Stream {
                stream_id: reply_stream,
                total_len,
            } => {
                if reply_stream != stream_id {
                    return Err(ClipboardError::Protocol);
                }
                read_full_incoming_stream(incoming, total_len, max_len).await
            }
        }
    }

    pub async fn check_selection(&self, entry_id: u64) -> Result<(), ClipboardError> {
        let reply = self
            .conn
            .call(
                move |req_id| CollabControl::ClipboardCheckSelectionRequest { req_id, entry_id },
                RPC_TIMEOUT,
            )
            .await
            .map_err(ipc_err_to_clipboard)?;
        match reply {
            CollabControl::ClipboardCheckSelectionResponse { result, .. } => result,
            _ => Err(ClipboardError::Protocol),
        }
    }

    pub async fn begin_paste(
        &self,
        entry_id: u64,
        format: Format,
    ) -> Result<CompanionPasteLease, ClipboardError> {
        let reply = self
            .conn
            .call(
                move |req_id| CollabControl::ClipboardBeginPasteRequest {
                    req_id,
                    entry_id,
                    format,
                },
                RPC_TIMEOUT,
            )
            .await
            .map_err(ipc_err_to_clipboard)?;
        match reply {
            CollabControl::ClipboardBeginPasteResponse {
                result: Ok(lease_id),
                ..
            } => Ok(CompanionPasteLease {
                conn: self.conn.clone(),
                lease_id,
            }),
            CollabControl::ClipboardBeginPasteResponse {
                result: Err(err), ..
            } => Err(err),
            _ => Err(ClipboardError::Protocol),
        }
    }

    pub async fn open_virtual_file(
        &self,
        lease: &CompanionPasteLease,
        file_index: u32,
        offset: u64,
    ) -> Result<ClipboardFileReader, ClipboardError> {
        ClipboardFileReader::open(self.conn.clone(), lease.lease_id, file_index, offset).await
    }

    pub fn report_render_outcome(&self, outcome: Result<(), ClipboardError>) {
        let (ok, error) = match outcome {
            Ok(()) => (true, None),
            Err(err) => (false, Some(err)),
        };
        let _ = self
            .conn
            .send_control_reliable(CollabControl::ClipboardRenderOutcome { ok, error });
    }
}

struct TrackedCompanionLease {
    lease: PasteLease,
    remote: Arc<CompanionPasteLease>,
    entry_retired: CancellationToken,
}

impl TrackedCompanionLease {
    fn is_live(&self) -> bool {
        !self.lease.ended.is_cancelled() && !self.entry_retired.is_cancelled()
    }
}

fn prune_retired_companion_leases(leases: &Mutex<HashMap<u64, TrackedCompanionLease>>) {
    let mut dropped = Vec::new();
    {
        let mut guard = leases.lock().unwrap_or_else(|e| e.into_inner());
        let retired_ids: Vec<u64> = guard
            .iter()
            .filter_map(|(&id, tracked)| (!tracked.is_live()).then_some(id))
            .collect();
        for id in retired_ids {
            if let Some(entry) = guard.remove(&id) {
                dropped.push(entry);
            }
        }
    }
    drop(dropped);
}

fn spawn_companion_lease_cleanup(
    leases: Arc<Mutex<HashMap<u64, TrackedCompanionLease>>>,
    lease_id: u64,
    lease: PasteLease,
    entry_retired: CancellationToken,
    backend_cancel: CancellationToken,
) {
    tokio::spawn(async move {
        let abort = tokio::select! {
            biased;
            _ = lease.ended.cancelled() => false,
            _ = entry_retired.cancelled() => true,
            _ = backend_cancel.cancelled() => true,
            _ = lease.activity().expired() => true,
        };
        if abort {
            lease.aborted.cancel();
        }
        let removed = leases
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&lease_id);
        drop(removed);
    });
}

/// Platform / test backend driven by [`CompanionClipboardRunner`] in Session N.
pub(crate) trait CompanionClipboardBackend: Send + Sync {
    fn read_if_current(
        &self,
        revision: HostRevision,
        format: Format,
    ) -> ClipboardFuture<'_, Vec<u8>>;

    fn pin_file_selection(
        &self,
        revision: HostRevision,
    ) -> ClipboardFuture<'_, Arc<dyn PinnedFileSelection>>;

    fn install_remote_delayed(
        self: Arc<Self>,
        entry_id: u64,
        expected_revision: HostRevision,
        formats: Vec<Format>,
        bridge: Arc<CompanionRemoteClipboardBridge>,
    ) -> ClipboardFuture<'static, ()>;

    fn clear_retired(&self);

    fn abort_paste(&self, _lease_id: u64, _error: ClipboardError) {}

    fn retire_remote_entries(&self, _entry_ids: &[u64]) {
        self.clear_retired();
    }
}

/// Adapter connecting a local [`LocalClipboardHost`] (`RelayHost`, e.g. Win32
/// clipboard on Windows or `TestClipboardController` in Linux unit tests) to
/// [`CompanionClipboardRunner`].
pub(crate) struct RelayHostCompanionBackend {
    host: Arc<dyn ClipboardHost>,
    permit: Arc<PeerPermit>,
    leases: Arc<Mutex<HashMap<u64, TrackedCompanionLease>>>,
    entries: Mutex<HashMap<u64, Weak<DelayedEntry>>>,
    bridge: Arc<Mutex<Option<Arc<CompanionRemoteClipboardBridge>>>>,
    cancel: CancellationToken,
}

impl RelayHostCompanionBackend {
    #[cfg(any(windows, test))]
    pub(crate) fn start() -> Result<(Arc<Self>, watch::Receiver<Snapshot>), ClipboardError> {
        let (render_tx, mut render_rx) = mpsc::channel::<RenderRequest>(16);
        let wake = Arc::new(Notify::new());
        let bridge: Arc<Mutex<Option<Arc<CompanionRemoteClipboardBridge>>>> =
            Arc::new(Mutex::new(None));
        let rendered_bridge = bridge.clone();
        let (host, changes) = LocalClipboardHost::start(
            render_tx,
            wake,
            Arc::new(move |outcome| {
                if let Some(b) = rendered_bridge
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                {
                    b.report_render_outcome(outcome);
                }
            }),
        )?;
        let leases: Arc<Mutex<HashMap<u64, TrackedCompanionLease>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let cancel = CancellationToken::new();

        let task_bridge = bridge.clone();
        let task_leases = leases.clone();
        let task_cancel = cancel.clone();
        tokio::spawn(async move {
            loop {
                let req = tokio::select! {
                    biased;
                    _ = task_cancel.cancelled() => break,
                    req = render_rx.recv() => match req {
                        Some(req) => req,
                        None => break,
                    },
                };
                let Some(active_bridge) = task_bridge
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
                else {
                    match req {
                        RenderRequest::Format { reply, .. } => {
                            let _ = reply.send(Err(ClipboardError::Unavailable));
                        }
                        RenderRequest::CheckSelection { reply, .. } => {
                            let _ = reply.send(Err(ClipboardError::Unavailable));
                        }
                        RenderRequest::BeginPaste { reply, .. } => {
                            let _ = reply.send(Err(ClipboardError::Unavailable));
                        }
                        RenderRequest::FileStream { access, .. } => {
                            access.fail(ClipboardError::Unavailable);
                        }
                    }
                    continue;
                };
                match req {
                    RenderRequest::Format {
                        entry,
                        format,
                        reply,
                        ..
                    } => {
                        let entry_id = entry.key.version.generation;
                        let bridge = active_bridge.clone();
                        tokio::spawn(async move {
                            let res = bridge.render_format(entry_id, format).await;
                            let _ = reply.send(res);
                        });
                    }
                    RenderRequest::CheckSelection { entry, reply } => {
                        let entry_id = entry.key.version.generation;
                        let bridge = active_bridge.clone();
                        tokio::spawn(async move {
                            let res = entry
                                .check_visibility(bridge.check_selection(entry_id))
                                .await;
                            let _ = reply.send(res);
                        });
                    }
                    RenderRequest::BeginPaste {
                        entry,
                        lease,
                        reply,
                    } => {
                        let entry_id = entry.key.version.generation;
                        let bridge = active_bridge.clone();
                        let leases_map = task_leases.clone();
                        let cleanup_cancel = task_cancel.clone();
                        tokio::spawn(async move {
                            let ended = lease.ended.clone();
                            let entry_retired = entry.retired();
                            match bridge.begin_paste(entry_id, Format::FileSelection).await {
                                Ok(remote_lease) => {
                                    if ended.is_cancelled()
                                        || entry_retired.is_cancelled()
                                        || cleanup_cancel.is_cancelled()
                                    {
                                        drop(remote_lease);
                                        let _ = reply.send(Err(ClipboardError::Gone));
                                        return;
                                    }
                                    let lease_id = remote_lease.lease_id();
                                    lease.commit(lease_id.to_string(), None);
                                    entry.set_paste(lease.clone());
                                    leases_map.lock().unwrap_or_else(|e| e.into_inner()).insert(
                                        lease_id,
                                        TrackedCompanionLease {
                                            remote: Arc::new(remote_lease),
                                            lease: lease.clone(),
                                            entry_retired: entry_retired.clone(),
                                        },
                                    );
                                    spawn_companion_lease_cleanup(
                                        leases_map,
                                        lease_id,
                                        lease,
                                        entry_retired,
                                        cleanup_cancel,
                                    );
                                    let _ = reply.send(Ok(()));
                                }
                                Err(err) => {
                                    let _ = reply.send(Err(err));
                                }
                            }
                        });
                    }
                    RenderRequest::FileStream {
                        access,
                        index,
                        expected_size,
                        chunks,
                        cancel: stream_cancel,
                        verified,
                    } => {
                        let lease_id = access
                            .paste_id
                            .as_deref()
                            .and_then(|s| s.parse::<u64>().ok());
                        let remote_lease = lease_id.and_then(|id| {
                            task_leases
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .get(&id)
                                .filter(|tracked| tracked.is_live())
                                .map(|tracked| tracked.remote.clone())
                        });
                        let Some(remote_lease) = remote_lease else {
                            access.fail(ClipboardError::Gone);
                            continue;
                        };
                        tokio::spawn(async move {
                            let reader = tokio::select! {
                                biased;
                                _ = stream_cancel.cancelled() => Err(ClipboardError::Gone),
                                error = access.interrupted() => Err(error),
                                res = remote_lease.open_file(index) => res,
                            };
                            let mut reader = match reader {
                                Ok(reader) => reader,
                                Err(err) => {
                                    access.fail(err);
                                    return;
                                }
                            };
                            if reader.size() != expected_size {
                                access.fail(ClipboardError::Protocol);
                                return;
                            }
                            let transfer = async {
                                loop {
                                    match reader
                                        .next_chunk()
                                        .await
                                        .map_err(vfile_io_to_clipboard)?
                                    {
                                        Some(chunk) => {
                                            access.activity.record(
                                                index,
                                                reader.reader.next_offset,
                                                false,
                                            )?;
                                            chunks
                                                .send(FileChunk::Data(chunk))
                                                .await
                                                .map_err(|_| ClipboardError::Stopped)?;
                                        }
                                        None => {
                                            chunks
                                                .send(FileChunk::Eof)
                                                .await
                                                .map_err(|_| ClipboardError::Stopped)?;
                                            verified.await.map_err(|_| ClipboardError::Stopped)?;
                                            return access.activity.record(
                                                index,
                                                expected_size,
                                                true,
                                            );
                                        }
                                    }
                                }
                            };
                            tokio::select! {
                                biased;
                                _ = stream_cancel.cancelled() => {}
                                _ = access.interrupted() => {}
                                result = transfer => {
                                    reader.complete(result);
                                    if let Err(error) = result {
                                        access.fail(error);
                                    }
                                }
                            }
                        });
                    }
                }
            }
        });

        Ok((
            Arc::new(Self {
                host,
                permit: Arc::new(PeerPermit::companion_local()),
                leases,
                entries: Mutex::new(HashMap::new()),
                bridge,
                cancel,
            }),
            changes,
        ))
    }

    pub(crate) fn shutdown(&self) {
        self.cancel.cancel();
        self.permit.revoke();
        self.host.clear_retired();
    }
}

impl Drop for RelayHostCompanionBackend {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl CompanionClipboardBackend for RelayHostCompanionBackend {
    fn read_if_current(
        &self,
        revision: HostRevision,
        format: Format,
    ) -> ClipboardFuture<'_, Vec<u8>> {
        Box::pin(async move {
            self.host
                .read_if_current(SourceRead {
                    revision,
                    format,
                    permit: self.permit.clone(),
                    cancel: self.cancel.child_token(),
                })
                .await
        })
    }

    fn pin_file_selection(
        &self,
        revision: HostRevision,
    ) -> ClipboardFuture<'_, Arc<dyn PinnedFileSelection>> {
        self.host.pin_file_selection(revision)
    }

    fn install_remote_delayed(
        self: Arc<Self>,
        entry_id: u64,
        expected_revision: HostRevision,
        formats: Vec<Format>,
        bridge: Arc<CompanionRemoteClipboardBridge>,
    ) -> ClipboardFuture<'static, ()> {
        *self.bridge.lock().unwrap_or_else(|e| e.into_inner()) = Some(bridge);
        let entry = Arc::new(DelayedEntry::new(
            EntryRef {
                source: self.permit.peer,
                version: EntryVersion {
                    instance: 1,
                    generation: entry_id,
                },
            },
            Instant::now() + ENTRY_TTL,
            self.permit.clone(),
        ));
        {
            let mut entries = self.entries.lock().unwrap();
            entries.retain(|_, entry| entry.strong_count() != 0);
            entries.insert(entry_id, Arc::downgrade(&entry));
        }
        Box::pin(async move {
            let result = self
                .host
                .install_delayed(entry, expected_revision, formats)
                .await;
            if result.is_err() {
                self.entries.lock().unwrap().remove(&entry_id);
            }
            result
        })
    }

    fn clear_retired(&self) {
        self.host.clear_retired();
        prune_retired_companion_leases(&self.leases);
    }

    fn abort_paste(&self, lease_id: u64, error: ClipboardError) {
        if let Some(tracked) = self.leases.lock().unwrap().get(&lease_id) {
            tracked.lease.fail(error);
        }
    }

    fn retire_remote_entries(&self, entry_ids: &[u64]) {
        let mut entries = self.entries.lock().unwrap();
        for id in entry_ids {
            if let Some(entry) = entries.remove(id).and_then(|entry| entry.upgrade()) {
                entry.retire();
            }
        }
        drop(entries);
        self.clear_retired();
    }
}

// One table per Conn #3 generation. Reserve in inbox order, before spawning:
// neither cancellation nor teardown can be overtaken by a late insertion.
struct PinSlot {
    _cancel: tokio_util::sync::DropGuard,
    selection: Option<Arc<dyn PinnedFileSelection>>,
}

#[derive(Default)]
struct CompanionPinnedState {
    selections: HashMap<u64, PinSlot>,
}

impl CompanionPinnedState {
    fn reserve(&mut self, id: u64) -> Result<CancellationToken, ClipboardError> {
        if self.selections.len() >= MAX_PINNED_COMPANION_SELECTIONS
            || self.selections.contains_key(&id)
        {
            return Err(ClipboardError::Busy);
        }
        let cancel = CancellationToken::new();
        self.selections.insert(
            id,
            PinSlot {
                _cancel: cancel.clone().drop_guard(),
                selection: None,
            },
        );
        Ok(cancel)
    }

    fn complete(
        &mut self,
        id: u64,
        cancel: &CancellationToken,
        pinned: Arc<dyn PinnedFileSelection>,
    ) -> Result<(), ClipboardError> {
        let slot = self.selections.get_mut(&id).ok_or(ClipboardError::Gone)?;
        if cancel.is_cancelled() {
            return Err(ClipboardError::Gone);
        }
        slot.selection = Some(pinned);
        Ok(())
    }
}

/// Companion-side clipboard runner that bridges a Session N [`CompanionClipboardBackend`]
/// to the Session 0 Service over Conn #3.
pub(crate) struct CompanionClipboardRunner {
    conn: Arc<CollabConn>,
    backend: Arc<dyn CompanionClipboardBackend>,
    bridge: Arc<CompanionRemoteClipboardBridge>,
    pinned: Mutex<CompanionPinnedState>,
}

impl CompanionClipboardRunner {
    pub(crate) fn new(
        conn: Arc<CollabConn>,
        backend: Arc<dyn CompanionClipboardBackend>,
    ) -> Arc<Self> {
        let bridge = Arc::new(CompanionRemoteClipboardBridge::new(conn.clone()));
        Arc::new(Self {
            conn,
            backend,
            bridge,
            pinned: Mutex::new(CompanionPinnedState::default()),
        })
    }

    pub(crate) fn remote_bridge(&self) -> Arc<CompanionRemoteClipboardBridge> {
        self.bridge.clone()
    }

    /// Spawns a task forwarding local clipboard snapshot updates to the Service.
    pub(crate) fn spawn_snapshot_forwarder(
        self: &Arc<Self>,
        mut changes: watch::Receiver<Snapshot>,
    ) -> tokio::task::JoinHandle<()> {
        let conn = self.conn.clone();
        tokio::spawn(async move {
            // Forward current baseline snapshot immediately on attach.
            let initial = changes.borrow_and_update().clone();
            if conn
                .send_control(CollabControl::ClipboardSnapshot {
                    revision: initial.revision.0,
                    formats: initial.formats,
                    owned: initial.owned,
                })
                .await
                .is_err()
            {
                return;
            }
            loop {
                tokio::select! {
                    biased;
                    _ = conn.cancel_token().cancelled() => break,
                    res = changes.changed() => {
                        if res.is_err() {
                            let _ = conn.send_control(CollabControl::ClipboardUnavailable).await;
                            break;
                        }
                        let snap = changes.borrow_and_update().clone();
                        if conn
                            .send_control(CollabControl::ClipboardSnapshot {
                                revision: snap.revision.0,
                                formats: snap.formats,
                                owned: snap.owned,
                            })
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
        })
    }

    /// Handles one inbound Service -> Companion clipboard control message.
    /// Returns `true` if handled, `false` if it belongs to another subsystem.
    pub(crate) async fn handle_control(self: &Arc<Self>, control: CollabControl) -> bool {
        match control {
            CollabControl::ClipboardReadRequest {
                req_id,
                revision,
                format,
                stream_id,
            } => {
                let this = self.clone();
                tokio::spawn(async move {
                    let result = match this
                        .backend
                        .read_if_current(HostRevision(revision), format)
                        .await
                    {
                        Ok(bytes) => {
                            send_payload_bytes(
                                &this.conn,
                                bytes,
                                stream_id,
                                ClipboardChunkSubkind::CompanionToService,
                            )
                            .await
                        }
                        Err(err) => Err(err),
                    };
                    let _ = this
                        .conn
                        .send_control(CollabControl::ClipboardReadResponse { req_id, result })
                        .await;
                });
                true
            }
            CollabControl::ClipboardPinFilesRequest { req_id, revision } => {
                let reservation = self.pinned.lock().unwrap().reserve(req_id);
                let cancel = match reservation {
                    Ok(cancel) => cancel,
                    Err(error) => {
                        self.conn
                            .send_control_reliable(CollabControl::ClipboardPinFilesResponse {
                                req_id,
                                result: Err(error),
                            });
                        return true;
                    }
                };
                let this = self.clone();
                tokio::spawn(async move {
                    let scan = async {
                        let pinned = this
                            .backend
                            .pin_file_selection(HostRevision(revision))
                            .await?;
                        let manifest = pinned.manifest().await?;
                        this.pinned
                            .lock()
                            .unwrap()
                            .complete(req_id, &cancel, pinned)?;
                        Ok((req_id, manifest))
                    };
                    let result = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return,
                        _ = this.conn.cancel_token().cancelled() => Err(ClipboardError::Unavailable),
                        result = scan => result,
                    };
                    let failed = result.is_err();
                    let sent =
                        this.conn
                            .send_control_reliable(CollabControl::ClipboardPinFilesResponse {
                                req_id,
                                result,
                            });
                    if failed || !sent {
                        this.pinned.lock().unwrap().selections.remove(&req_id);
                    }
                });
                true
            }
            CollabControl::Extension {
                req_id: None,
                kind,
                payload_json,
            } if kind == CANCEL_PIN => {
                match payload_json.parse::<u64>() {
                    Ok(id) => {
                        self.pinned.lock().unwrap().selections.remove(&id);
                    }
                    Err(_) => self.conn.close("invalid_clipboard_pin_cancellation"),
                }
                true
            }
            CollabControl::ClipboardUnpinFiles { selection_id } => {
                let mut state = self.pinned.lock().unwrap_or_else(|e| e.into_inner());
                state.selections.remove(&selection_id);
                true
            }
            CollabControl::ClipboardPinnedFileStreamOpen {
                req_id,
                selection_id,
                file_index,
                offset,
                stream_id,
            } => {
                let pinned = self
                    .pinned
                    .lock()
                    .unwrap()
                    .selections
                    .get(&selection_id)
                    .and_then(|slot| slot.selection.clone());
                let Some(pinned) = pinned else {
                    let _ = self
                        .conn
                        .send_control(CollabControl::ClipboardPinnedFileStreamOpenResponse {
                            req_id,
                            result: Err(ClipboardError::Gone),
                        })
                        .await;
                    return true;
                };
                let this = self.clone();
                tokio::spawn(async move {
                    let mut stream = match pinned.open_stream(file_index, offset).await {
                        Ok(stream) => stream,
                        Err(err) => {
                            let _ = this
                                .conn
                                .send_control(
                                    CollabControl::ClipboardPinnedFileStreamOpenResponse {
                                        req_id,
                                        result: Err(err),
                                    },
                                )
                                .await;
                            return;
                        }
                    };
                    let size = stream.size();
                    let outgoing = match this.conn.open_outgoing_stream(
                        stream_id,
                        BinaryChannelKind::ClipboardChunk,
                        ClipboardChunkSubkind::CompanionToService as u8,
                    ) {
                        Ok(s) => s,
                        Err(err) => {
                            let _ = this
                                .conn
                                .send_control(
                                    CollabControl::ClipboardPinnedFileStreamOpenResponse {
                                        req_id,
                                        result: Err(ipc_err_to_clipboard(err)),
                                    },
                                )
                                .await;
                            return;
                        }
                    };
                    if this
                        .conn
                        .send_control(CollabControl::ClipboardPinnedFileStreamOpenResponse {
                            req_id,
                            result: Ok(size),
                        })
                        .await
                        .is_err()
                    {
                        return;
                    }
                    let mut wire_offset = offset;
                    loop {
                        match stream.next_chunk().await {
                            Ok(Some(chunk)) => {
                                let mut pos = 0usize;
                                while pos < chunk.len() {
                                    let end = (pos + COLLAB_CHUNK_MAX_PAYLOAD).min(chunk.len());
                                    if outgoing
                                        .send_chunk(wire_offset, &chunk[pos..end])
                                        .await
                                        .is_err()
                                    {
                                        let _ =
                                            outgoing.finish_err("pinned stream write failed").await;
                                        return;
                                    }
                                    wire_offset += (end - pos) as u64;
                                    pos = end;
                                }
                            }
                            Ok(None) => {
                                let _ = outgoing.finish_ok().await;
                                return;
                            }
                            Err(err) => {
                                let _ = outgoing.finish_err(err.to_string()).await;
                                return;
                            }
                        }
                    }
                });
                true
            }
            CollabControl::ClipboardInstallDelayedRequest {
                req_id,
                entry_id,
                expected_revision,
                formats,
                file_manifest: _,
            } => {
                // Register the entry in inbox order. Retirement must find it
                // even if the install task has not been polled yet.
                let install = self.backend.clone().install_remote_delayed(
                    entry_id,
                    HostRevision(expected_revision),
                    formats,
                    self.bridge.clone(),
                );
                let conn = self.conn.clone();
                tokio::spawn(async move {
                    let result = install.await;
                    let _ = conn
                        .send_control(CollabControl::ClipboardInstallDelayedResponse {
                            req_id,
                            result,
                        })
                        .await;
                });
                true
            }
            CollabControl::ClipboardClearRetired => {
                self.backend.clear_retired();
                true
            }
            CollabControl::Extension {
                req_id: None,
                kind,
                payload_json,
            } if kind == ABORT_PASTE => {
                match serde_json::from_str::<(u64, ClipboardError)>(&payload_json) {
                    Ok((lease_id, error)) => self.backend.abort_paste(lease_id, error),
                    Err(_) => self.conn.close("invalid_clipboard_paste_failure"),
                }
                true
            }
            CollabControl::Extension {
                req_id: None,
                kind,
                payload_json,
            } if kind == RETIRE_ENTRIES => {
                match serde_json::from_str::<Vec<u64>>(&payload_json) {
                    Ok(ids) if ids.len() <= MAX_RETAINED_SERVICE_ENTRIES => {
                        self.backend.retire_remote_entries(&ids);
                    }
                    _ => self.conn.close("invalid_clipboard_retirement"),
                }
                true
            }
            _ => false,
        }
    }

    pub(crate) fn clear_pinned(&self) {
        let mut state = self.pinned.lock().unwrap();
        state.selections.clear();
    }
}

#[cfg(test)]
mod vfile_integrity_tests {
    use super::*;

    #[test]
    fn cancelled_scans_never_consume_a_pin_slot() {
        let mut state = CompanionPinnedState::default();
        let selection = Arc::new(ServicePinnedFileSelection {
            hub: Arc::new(CollabHub::new()),
            bridge_id: 1,
            selection_id: 1,
            manifest: FileSelectionManifest { entries: vec![] },
        });
        for id in 1..=32 {
            let scan = state.reserve(id).unwrap();
            if id % 2 == 0 {
                state.complete(id, &scan, selection.clone()).unwrap();
            }
            state.selections.remove(&id);
            assert!(scan.is_cancelled());
            assert_eq!(
                state.complete(id, &scan, selection.clone()),
                Err(ClipboardError::Gone)
            );
            assert_eq!(Arc::strong_count(&selection), 1);
            assert!(state.selections.is_empty());
        }
        let active = state.reserve(33).unwrap();
        state.selections.clear();
        assert!(active.is_cancelled());
    }

    #[test]
    fn an_empty_companion_snapshot_cannot_be_read_as_a_clipboard_source() {
        let mut state = ServiceClipboardState::new();
        state.observe(1, COMPANION_FORMATS.to_vec(), false);
        for &format in COMPANION_FORMATS {
            assert!(state.check_local_source(Some(format)).is_ok());
        }
        state.observe(2, Vec::new(), false);
        for &format in COMPANION_FORMATS {
            assert!(matches!(
                state.check_local_source(Some(format)),
                Err(ClipboardError::Gone)
            ));
        }
    }

    async fn connect(
        hub: &Arc<CollabHub>,
        cancel: &CancellationToken,
    ) -> (
        crate::windows_service::collab_bridge::CollabClient,
        mpsc::Receiver<CollabControl>,
        tokio::task::JoinHandle<()>,
    ) {
        use crate::windows_service::{
            collab_bridge::CollabClient,
            ipc::{
                ControlMessage, FrameReader, IPC_VERSION, IpcFrame, PipeRole, ValidatedPipeClient,
                write_control_with_timeout,
            },
        };

        let (mut server_io, client_io) = tokio::io::duplex(64 * 1024);
        let hub_clone = hub.clone();
        let server_cancel = cancel.clone();
        let server = tokio::spawn(async move {
            let mut reader = FrameReader::new();
            let hello = match reader.read_frame(&mut server_io).await.expect("hello") {
                IpcFrame::Control(ctrl) => ctrl,
                other => panic!("expected control Hello, got {other:?}"),
            };
            let (session_id, pid) = match hello {
                ControlMessage::Hello {
                    role: PipeRole::UserCollab,
                    session_id,
                    pid,
                    ..
                } => (session_id, pid),
                other => panic!("unexpected hello: {other:?}"),
            };
            write_control_with_timeout(
                &mut server_io,
                &ControlMessage::Welcome {
                    service_name: "MioCubeClipTest".into(),
                    service_pid: std::process::id(),
                    active_console_session: Some(session_id),
                    protocol_version: IPC_VERSION,
                },
                Duration::from_secs(2),
            )
            .await
            .expect("welcome");
            let _ = hub_clone
                .serve_connection(
                    server_io,
                    reader,
                    ValidatedPipeClient { pid, session_id },
                    1,
                    server_cancel.clone(),
                    server_cancel.clone(),
                    server_cancel,
                )
                .await;
        });

        let (client, inbox) = CollabClient::connect_stream(
            client_io,
            1002,
            1,
            vec![CAP_CLIPBOARD_V1.to_owned()],
            cancel.clone(),
        )
        .await
        .expect("connect collab");
        while hub.active().is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        (client, inbox, server)
    }

    #[tokio::test]
    async fn dropped_pin_cancels_the_dispatched_rpc_and_manifest_reads_do_not_refresh() {
        let hub = Arc::new(CollabHub::new());
        let wake = Arc::new(Notify::new());
        let (tx, mut renders) = mpsc::channel(2);
        let (host, _) = ServiceClipboardHost::new(hub.clone(), tx, wake.clone(), Arc::new(|_| {}));
        hub.register_handler(host.clone());
        let cancel = CancellationToken::new();
        let (_client, mut inbox, server) = connect(&hub, &cancel).await;
        let conn = hub.active().unwrap().conn;
        let entry = Arc::new(DelayedEntry::new(
            EntryRef {
                source: PeerPermit::companion_local().peer,
                version: EntryVersion {
                    instance: 1,
                    generation: 1,
                },
            },
            Instant::now() + ENTRY_TTL,
            Arc::new(PeerPermit::companion_local()),
        ));
        {
            let mut state = host.state.lock().unwrap();
            state.observe(1, vec![Format::FileSelection], false);
            state.remote_entries.insert(
                1,
                ServiceRemoteEntry {
                    entry: entry.clone(),
                    manifest: Arc::new(OnceCell::new()),
                },
            );
        }
        let mut pin = host.pin_file_selection(host.observed().revision);
        let request = tokio::select! {
            _ = &mut pin => panic!("pin finished without a reply"),
            request = inbox.recv() => request.unwrap(),
        };
        let CollabControl::ClipboardPinFilesRequest { req_id, .. } = request else {
            panic!("expected pin")
        };
        drop(pin);
        let message = tokio::time::timeout(Duration::from_secs(2), inbox.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            message,
            CollabControl::Extension {
                req_id: None,
                kind: CANCEL_PIN.into(),
                payload_json: req_id.to_string(),
            }
        );

        let mut first = std::pin::pin!(host.fetch_or_get_manifest(&conn, 1, &entry));
        let mut second = std::pin::pin!(host.fetch_or_get_manifest(&conn, 1, &entry));
        assert!(futures_util::poll!(&mut first).is_pending());
        assert!(futures_util::poll!(&mut second).is_pending());
        let RenderRequest::Format { reply, .. } = renders.try_recv().unwrap() else {
            panic!("expected manifest")
        };
        assert!(renders.try_recv().is_err());
        let wire = FileSelectionManifest {
            entries: vec![crate::clipboard::FileSelectionEntry {
                path: "one.txt".into(),
                directory: false,
                size: 1,
            }],
        }
        .to_wire()
        .unwrap();
        reply.send(Ok(wire)).unwrap();
        let (a, _) = first.await.unwrap();
        let (b, _) = second.await.unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        assert!(futures_util::poll!(std::pin::pin!(wake.notified())).is_pending());
        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
    }

    #[tokio::test]
    async fn clear_retired_preserves_live_paste_leases_and_releases_ended_ones() {
        struct LeaseReleaseRecorder {
            released: Mutex<Vec<u64>>,
        }
        impl CollabSubsystemHandler for LeaseReleaseRecorder {
            fn capabilities(&self) -> &'static [&'static str] {
                &[CAP_CLIPBOARD_V1]
            }
            fn on_attach(&self, _attachment: &CollabAttachment) {}
            fn on_detach(&self, _bridge_id: u64, _reason: &str) {}
            fn handle_message(
                self: Arc<Self>,
                _bridge_id: u64,
                _conn: &Arc<CollabConn>,
                message: &CollabControl,
            ) -> bool {
                if let CollabControl::ClipboardPasteLeaseRelease { lease_id } = message {
                    self.released
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(*lease_id);
                    return true;
                }
                false
            }
        }

        let hub = Arc::new(CollabHub::new());
        let recorder = Arc::new(LeaseReleaseRecorder {
            released: Mutex::new(Vec::new()),
        });
        hub.register_handler(recorder.clone());

        let cancel = CancellationToken::new();
        let (client, _inbox, server) = connect(&hub, &cancel).await;
        let leases: Arc<Mutex<HashMap<u64, TrackedCompanionLease>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let live_lease = PasteLease::new();
        let live_retired = CancellationToken::new();
        let ended_lease = PasteLease::new();
        let ended_retired = CancellationToken::new();
        let auto_lease = PasteLease::new();
        auto_lease.commit("30".into(), None);
        let auto_ended = auto_lease.ended.clone();
        let auto_retired = CancellationToken::new();

        {
            let mut map = leases.lock().unwrap_or_else(|e| e.into_inner());
            map.insert(
                10,
                TrackedCompanionLease {
                    remote: Arc::new(CompanionPasteLease {
                        conn: client.conn().clone(),
                        lease_id: 10,
                    }),
                    lease: live_lease,
                    entry_retired: live_retired.clone(),
                },
            );
            map.insert(
                20,
                TrackedCompanionLease {
                    remote: Arc::new(CompanionPasteLease {
                        conn: client.conn().clone(),
                        lease_id: 20,
                    }),
                    lease: ended_lease.clone(),
                    entry_retired: ended_retired.clone(),
                },
            );
            map.insert(
                30,
                TrackedCompanionLease {
                    remote: Arc::new(CompanionPasteLease {
                        conn: client.conn().clone(),
                        lease_id: 30,
                    }),
                    lease: auto_lease.clone(),
                    entry_retired: auto_retired.clone(),
                },
            );
        }
        spawn_companion_lease_cleanup(
            leases.clone(),
            30,
            auto_lease,
            auto_retired.clone(),
            cancel.clone(),
        );

        // End lease 20 and run clear_retired: lease 20 must be dropped while live lease 10 survives!
        ended_lease.ended.cancel();
        prune_retired_companion_leases(&leases);
        {
            let map = leases.lock().unwrap_or_else(|e| e.into_inner());
            assert!(
                map.contains_key(&10),
                "live committed paste lease must survive clear_retired"
            );
            assert!(
                !map.contains_key(&20),
                "ended paste lease must be pruned on clear_retired"
            );
            assert!(
                map.contains_key(&30),
                "other live paste lease must survive clear_retired"
            );
        }

        // End lease 30 asynchronously: watcher must remove it and trigger release without clear_retired.
        auto_ended.cancel();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let released = recorder
                .released
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if released.contains(&20) && released.contains(&30) {
                assert!(
                    !released.contains(&10),
                    "live lease 10 must not be released"
                );
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for ClipboardPasteLeaseRelease for 20 & 30; got {released:?}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(leases.lock().unwrap_or_else(|e| e.into_inner()).len(), 1);

        let (render_tx, _render_rx) = mpsc::channel(1);
        let (host, _) = ServiceClipboardHost::new(
            hub.clone(),
            render_tx,
            Arc::new(Notify::new()),
            Arc::new(|_| {}),
        );
        hub.register_handler(host.clone());
        let conn = hub.active().unwrap().conn;
        let entry = Arc::new(DelayedEntry::new(
            EntryRef {
                source: PeerPermit::companion_local().peer,
                version: EntryVersion {
                    instance: 1,
                    generation: 1,
                },
            },
            Instant::now() + ENTRY_TTL,
            Arc::new(PeerPermit::companion_local()),
        ));
        let live = PasteLease::new();
        let released = PasteLease::new();
        let expired = PasteLease::new();
        {
            let mut state = host.state.lock().unwrap();
            for (id, lease) in [(1, &live), (2, &released), (3, &expired)] {
                state.active_leases.insert(
                    id,
                    ActiveServiceLease {
                        opens: HashMap::new(),
                        entry_id: 1,
                        entry: entry.clone(),
                        lease: lease.clone(),
                    },
                );
            }
        }
        assert!(host.clone().handle_message(
            conn.bridge_id(),
            &conn,
            &CollabControl::ClipboardPasteLeaseRelease { lease_id: 2 },
        ));
        expired.commit("3".into(), Some(Duration::ZERO));
        host.watch_paste_lease(&conn, 3, expired.clone(), entry.clone());
        tokio::time::timeout(Duration::from_secs(2), expired.aborted.cancelled())
            .await
            .expect("expiry aborts the specific lease");
        assert!(released.ended.is_cancelled());
        assert!(!released.aborted.is_cancelled());
        assert!(!live.ended.is_cancelled());
        let ids: Vec<_> = host
            .state
            .lock()
            .unwrap()
            .active_leases
            .keys()
            .copied()
            .collect();
        assert_eq!(ids, [1]);

        host.close().await;
        assert!(live.aborted.is_cancelled());
        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
    }
}

//! Conn #3 cross-screen FileDrag bridge (`CompanionDesktopDragHost` & `CompanionDragRunner`).
//!
//! Security & lifecycle boundary (ADR 0028, MIOPUNCH-293 T5-A):
//! - Session 0 Service NEVER creates OLE windows or calls `DoDragDrop`.
//! - `CompanionDesktopDragHost` implements [`DesktopDragHost`] on the Service
//!   and proxies `arm_drag_edge`, `clear_drag_edge`, and `prepare_drop` /
//!   `RemoteIncomingDrag` (`activate`, `release`, `cancel`, `claim`, `save`,
//!   `discard`) over Conn #3 to the active Session N User Companion.
//! - On `CollabDetach`, `CompanionDesktopDragHost` immediately clears
//!   `desktop_input.set_drag_host(None)`, cancels all in-flight drags, and
//!   invokes `callbacks.discard()` on every unclaimed drop. Normal keyboard /
//!   mouse crossing via `DesktopHost` remains completely unaffected while
//!   inbound `EnterSelection` declines explicitly with
//!   `"target user session unavailable for file drag-and-drop"`.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::{Semaphore, oneshot};
use tokio_util::sync::CancellationToken;
#[cfg(not(test))]
use tracing::debug;
use tracing::warn;

use crate::{
    desktop_input::Point,
    file_transfer::{
        self, FileError, FileFuture, FileOffer, FileSink, FileSource, TreeEntry, TreeKind,
    },
    native_client::ClientError,
    native_desktop_input::{
        Capture, CaptureQueue, CompanionDragSelection, DesktopDragHost, DragStreamAdapter,
        DropCallbacks, FileDragSource, FocusStop, IncomingDrag, NativeDesktopInput, PrepareDrop,
        SELECTION_METADATA_LIMIT, SaveDrop, StreamDrop, drag_metadata_budget, drag_root_minimum,
    },
    native_file_transfer::{
        DragEntry, DragSelection, DragSource, DropDestinationStorage, InteractiveDragSource,
        ReceiveBody, open_drag_destination,
    },
    windows_service::{
        collab_bridge::{
            CollabAttachment, CollabConn, CollabHub, CollabSubsystemHandler, IncomingCollabStream,
            OutgoingCollabStream,
        },
        collab_proto::{
            CAP_FILE_DRAG_V1, COLLAB_CHUNK_MAX_PAYLOAD, COLLAB_MAX_INFLIGHT_RPCS, CollabControl,
            CollabDragSelection, FileChunkSubkind,
        },
        ipc::BinaryChannelKind,
    },
};

pub const FILE_DRAG_UNAVAILABLE_ERROR: &str =
    "target user session unavailable for file drag-and-drop";
pub const SERVICE_DRAG_FILE_IO_UNAVAILABLE: &str = "Session 0 service refuses direct file drag I/O; file transfer must run in the User Companion process";
const DRAG_RPC_TIMEOUT: Duration = Duration::from_secs(10);
// This limits active selections, not the number of roots in one gesture.
const MAX_ACTIVE_DRAG_SESSIONS: usize = 64;

const DRAG_STREAM_KIND: &str = "file_drag_stream_v1";
const DROP_RECORD: u64 = u64::MAX;

// Conn #3 already routes binary FileChunk streams with bounded credit. The
// extension carries only drag metadata and one-shot stream open requests.
#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum DragStreamControl {
    SaveFinished {
        drop_id: u64,
        result: Result<(), String>,
    },
    Selected {
        id: u64,
        cursor: Point,
        delta: Point,
        selection: CollabDragSelection,
    },
    Read {
        id: u64,
        index: usize,
        entry: Option<u64>,
        offset: u64,
        stream: u64,
    },
    Manifest {
        id: u64,
        index: usize,
        stream: u64,
    },
    ReleaseSelection {
        id: u64,
    },
    Write {
        drop_id: u64,
        stream: u64,
        offer: FileOffer,
    },
}

impl DragStreamControl {
    fn encode(&self) -> CollabControl {
        CollabControl::Extension {
            req_id: None,
            kind: DRAG_STREAM_KIND.into(),
            payload_json: serde_json::to_string(self).expect("serializable drag control"),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum DropRecord {
    Entry { entry: TreeEntry },
    FinishEntry,
}

struct RemoteSelection {
    conn: Arc<CollabConn>,
    id: u64,
    state: Arc<Mutex<ServiceDragState>>,
}

impl Drop for RemoteSelection {
    fn drop(&mut self) {
        let mut state = self.state.lock().unwrap();
        if state.attached_bridge_id == Some(self.conn.bridge_id()) {
            state.outgoing_drags.remove(&self.id);
        }
        let _ = self
            .conn
            .send_control_reliable(DragStreamControl::ReleaseSelection { id: self.id }.encode());
    }
}

struct RemoteDragSource(Arc<RemoteSelection>);

impl DragSource for RemoteDragSource {
    fn open(&self, index: usize, entry: Option<u64>, size: u64) -> Box<dyn FileSource + Send> {
        Box::new(RemoteDragFile {
            selection: self.0.clone(),
            index,
            entry,
            size,
            cursor: None,
        })
    }

    fn manifest(&self, index: usize, count: u64) -> FileFuture<'_, Vec<DragEntry>> {
        Box::pin(async move {
            if count > file_transfer::MAX_TREE_ENTRIES {
                return Err(FileError::InvalidFile);
            }
            let conn = &self.0.conn;
            let stream = conn.allocate_stream_id();
            let mut reader = conn
                .register_incoming_stream(
                    stream,
                    BinaryChannelKind::FileChunk,
                    FileChunkSubkind::SendRead as u8,
                )
                .map_err(|_| FileError::SourceFailed)?;
            conn.send_control(
                DragStreamControl::Manifest {
                    id: self.0.id,
                    index,
                    stream,
                }
                .encode(),
            )
            .await
            .map_err(|_| FileError::SourceFailed)?;
            let mut entries = Vec::new();
            while let Some((offset, body)) = drag_chunk(&mut reader).await? {
                if offset != entries.len() as u64 {
                    return Err(FileError::InvalidFile);
                }
                let batch: Vec<DragEntry> =
                    serde_json::from_slice(body.payload()).map_err(|_| FileError::InvalidFile)?;
                if batch.is_empty() || (entries.len() + batch.len()) as u64 > count {
                    return Err(FileError::InvalidFile);
                }
                entries.extend(batch);
            }
            if entries.len() as u64 != count {
                return Err(FileError::InvalidFile);
            }
            Ok(entries)
        })
    }
}

type DragBody = miocube_types::host_ipc::frame::BinaryPayload<zeroize::Zeroizing<Vec<u8>>>;

async fn drag_chunk(
    stream: &mut IncomingCollabStream,
) -> Result<Option<(u64, DragBody)>, FileError> {
    tokio::time::timeout(DRAG_RPC_TIMEOUT, stream.next_owned_chunk())
        .await
        .map_err(|_| FileError::SourceFailed)?
        .map_err(|_| FileError::SourceFailed)
}

struct DragReadCursor {
    offset: u64,
    stream: IncomingCollabStream,
    buffered: Option<DragBody>,
}

struct RemoteDragFile {
    selection: Arc<RemoteSelection>,
    index: usize,
    entry: Option<u64>,
    size: u64,
    cursor: Option<DragReadCursor>,
}

impl FileSource for RemoteDragFile {
    fn read_at(&mut self, offset: u64, length: usize) -> FileFuture<'_, Vec<u8>> {
        Box::pin(async move {
            if offset
                .checked_add(length as u64)
                .is_none_or(|end| end > self.size)
            {
                return Err(FileError::SourceFailed);
            }
            if length == 0 {
                return Ok(Vec::new());
            }
            // Taking ownership here also resets the stream when a read future
            // is cancelled between receiving a frame and returning its bytes.
            let mut cursor = match self.cursor.take() {
                Some(cursor) if cursor.offset == offset => cursor,
                _ => {
                    let conn = &self.selection.conn;
                    let stream = conn.allocate_stream_id();
                    let reader = conn
                        .register_incoming_stream(
                            stream,
                            BinaryChannelKind::FileChunk,
                            FileChunkSubkind::SendRead as u8,
                        )
                        .map_err(|_| FileError::SourceFailed)?;
                    conn.send_control(
                        DragStreamControl::Read {
                            id: self.selection.id,
                            index: self.index,
                            entry: self.entry,
                            offset,
                            stream,
                        }
                        .encode(),
                    )
                    .await
                    .map_err(|_| FileError::SourceFailed)?;
                    DragReadCursor {
                        offset,
                        stream: reader,
                        buffered: None,
                    }
                }
            };
            let mut result = Vec::with_capacity(length);
            while result.len() < length {
                let mut body = match cursor.buffered.take() {
                    Some(body) => body,
                    None => {
                        let (start, body) = drag_chunk(&mut cursor.stream)
                            .await?
                            .ok_or(FileError::SourceFailed)?;
                        if start != cursor.offset
                            || body.payload().is_empty()
                            || body.payload().len() as u64 > self.size - cursor.offset
                        {
                            return Err(FileError::SourceFailed);
                        }
                        body
                    }
                };
                // FileSource requires a Vec. Copy directly into its final
                // allocation and retain any suffix in the original wiping frame.
                let take = body.payload().len().min(length - result.len());
                result.extend_from_slice(&body.payload()[..take]);
                if take < body.payload().len() {
                    body.advance(take).map_err(|_| FileError::SourceFailed)?;
                    cursor.buffered = Some(body);
                }
                cursor.offset += take as u64;
            }
            if cursor.offset == self.size {
                if drag_chunk(&mut cursor.stream).await?.is_some() {
                    return Err(FileError::SourceFailed);
                }
            } else {
                self.cursor = Some(cursor);
            }
            Ok(result)
        })
    }
}

struct RemoteDropStorage {
    conn: Arc<CollabConn>,
    drop_id: u64,
}

impl DropDestinationStorage for RemoteDropStorage {
    fn open_receive<'a>(&'a self, offer: &'a FileOffer) -> FileFuture<'a, ReceiveBody> {
        Box::pin(async move {
            let stream = self.conn.allocate_stream_id();
            let mut reply = self
                .conn
                .register_incoming_stream(
                    stream,
                    BinaryChannelKind::FileChunk,
                    FileChunkSubkind::SendRead as u8,
                )
                .map_err(|_| FileError::SaveFailed)?;
            let body = self
                .conn
                .open_outgoing_stream(
                    stream,
                    BinaryChannelKind::FileChunk,
                    FileChunkSubkind::ReceiveWrite as u8,
                )
                .map_err(|_| FileError::SaveFailed)?;
            self.conn
                .send_control(
                    DragStreamControl::Write {
                        drop_id: self.drop_id,
                        stream,
                        offer: offer.clone(),
                    }
                    .encode(),
                )
                .await
                .map_err(|_| FileError::SaveFailed)?;
            // The pipe reader can receive binary data ahead of the control
            // dispatcher. Wait until the companion has registered the stream.
            let ready = tokio::time::timeout(DRAG_RPC_TIMEOUT, reply.next_owned_chunk())
                .await
                .map_err(|_| FileError::SaveFailed)?
                .map_err(|_| FileError::SaveFailed)?;
            if !ready.is_some_and(|(offset, body)| offset == 0 && body.payload().is_empty()) {
                return Err(FileError::SaveFailed);
            }
            Ok(Box::new(RemoteDropSink {
                body: Some(body),
                reply,
                pending_entry: None,
                saved: None,
            }) as ReceiveBody)
        })
    }
}

struct RemoteDropSink {
    body: Option<OutgoingCollabStream>,
    reply: IncomingCollabStream,
    pending_entry: Option<TreeEntry>,
    saved: Option<PathBuf>,
}

impl RemoteDropSink {
    async fn record(&self, record: DropRecord) -> Result<(), FileError> {
        let body = self.body.as_ref().ok_or(FileError::SaveFailed)?;
        let bytes = serde_json::to_vec(&record).map_err(|_| FileError::InvalidFile)?;
        body.send_chunk(DROP_RECORD, &bytes)
            .await
            .map_err(|_| FileError::SaveFailed)
    }

    async fn flush_entry(&mut self) -> Result<(), FileError> {
        if let Some(entry) = self.pending_entry.clone() {
            self.record(DropRecord::Entry { entry }).await?;
            self.pending_entry = None;
        }
        Ok(())
    }
}

impl FileSink for RemoteDropSink {
    fn verify_tree(&mut self) -> FileFuture<'_, ()> {
        // Only the companion holds staging handles. Its inventory walk gates
        // the saved-path reply after the final body marker.
        Box::pin(async move {
            if self.pending_entry.is_some() {
                return Err(FileError::IntegrityMismatch);
            }
            Ok(())
        })
    }

    fn begin_entry(&mut self, entry: &TreeEntry) -> Result<(), FileError> {
        self.pending_entry = Some(entry.clone());
        Ok(())
    }

    fn finish_entry(&mut self) -> FileFuture<'_, ()> {
        Box::pin(async move {
            self.flush_entry().await?;
            self.record(DropRecord::FinishEntry).await
        })
    }

    fn write(&mut self, offset: u64, bytes: Vec<u8>) -> FileFuture<'_, ()> {
        Box::pin(async move {
            self.flush_entry().await?;
            self.body
                .as_ref()
                .ok_or(FileError::SaveFailed)?
                .send_chunk(offset, &bytes)
                .await
                .map_err(|_| FileError::SaveFailed)
        })
    }

    fn save(&mut self) -> FileFuture<'_, String> {
        Box::pin(async move {
            self.body
                .take()
                .ok_or(FileError::SaveFailed)?
                .finish_ok()
                .await
                .map_err(|_| FileError::SaveFailed)?;
            let receipt = self
                .reply
                .next_owned_chunk()
                .await
                .map_err(|_| FileError::SaveFailed)?
                .filter(|(offset, _)| *offset == 1)
                .ok_or(FileError::SaveFailed)?;
            let path = PathBuf::from(
                std::str::from_utf8(receipt.1.payload()).map_err(|_| FileError::SaveFailed)?,
            );
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .filter(|name| path.is_absolute() && file_transfer::is_basename(name))
                .ok_or(FileError::SaveFailed)?
                .to_owned();
            if self
                .reply
                .next_owned_chunk()
                .await
                .map_err(|_| FileError::SaveFailed)?
                .is_some()
            {
                return Err(FileError::SaveFailed);
            }
            self.saved = Some(path);
            Ok(name)
        })
    }

    fn local_path(&self) -> Option<&std::path::Path> {
        self.saved.as_deref()
    }

    fn discard(&mut self) -> FileFuture<'_, ()> {
        Box::pin(async move {
            if let Some(body) = self.body.take() {
                body.finish(Some("drop discarded".into()))
                    .await
                    .map_err(|_| FileError::SaveFailed)?;
            }
            Ok(())
        })
    }
}

const PRIVILEGED_OS_ROOTS: &[&str] = &[
    "windows",
    "programdata",
    "program files",
    "program files (x86)",
    "system volume information",
    "$recycle.bin",
    "etc",
    "usr",
    "root",
    "bin",
    "sbin",
    "sys",
    "proc",
    "boot",
    "dev",
];

fn validate_drag_path_syntax(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed != raw {
        return Err("drag path must not be empty or have surrounding whitespace".to_owned());
    }
    if raw.bytes().any(|b| b < 0x20) {
        return Err("drag path contains NUL or control characters".to_owned());
    }
    if raw.starts_with(r"\\") || raw.starts_with("//") {
        return Err("UNC and Win32 device drag paths are rejected".to_owned());
    }

    let bytes = raw.as_bytes();
    let is_windows_abs = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/');
    let is_posix_abs = bytes.first() == Some(&b'/');
    if !is_windows_abs && !is_posix_abs {
        return Err("drag path must be an absolute local path".to_owned());
    }

    let remainder = if is_windows_abs { &raw[3..] } else { &raw[1..] };
    if remainder.contains(':') {
        return Err("NTFS alternate data stream syntax is rejected".to_owned());
    }

    let mut first_segment: Option<&str> = None;
    for segment in remainder.split(['/', '\\']) {
        if segment.is_empty() {
            continue;
        }
        if segment == "." || segment == ".." || (is_windows_abs && segment.ends_with(['.', ' '])) {
            return Err("relative traversal segments are rejected in drag paths".to_owned());
        }
        if first_segment.is_none() {
            first_segment = Some(segment);
        }
    }

    let Some(root_segment) = first_segment else {
        return Err("drag path cannot target filesystem root directly".to_owned());
    };
    let root_lower = root_segment.to_ascii_lowercase();
    if PRIVILEGED_OS_ROOTS.contains(&root_lower.as_str()) {
        return Err(format!(
            "drag path targeting privileged system directory '{root_segment}' is rejected"
        ));
    }

    Ok(PathBuf::from(raw))
}

// Companion-side only. Validate every ancestor before inspecting a child so
// neither directory junctions nor symlinks are followed during validation.
fn validate_companion_drag_path(raw: &str, expect_directory: bool) -> Result<PathBuf, String> {
    let path = validate_drag_path_syntax(raw)?;
    if !path.is_absolute() {
        return Err("drag path must be absolute on this host".into());
    }
    let ancestors: Vec<_> = path.ancestors().collect();
    for component in ancestors.into_iter().rev() {
        let metadata = match std::fs::symlink_metadata(component) {
            Ok(metadata) => metadata,
            Err(error)
                if expect_directory
                    && component == path.as_path()
                    && error.kind() == std::io::ErrorKind::NotFound =>
            {
                // A new leaf directory may be created under a validated parent.
                continue;
            }
            Err(error) => return Err(format!("could not inspect drag path: {error}")),
        };
        let reparse = metadata.file_type().is_symlink();
        #[cfg(windows)]
        let reparse = {
            use std::os::windows::fs::MetadataExt;
            reparse
                || metadata.file_attributes()
                    & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
                    != 0
        };
        if reparse {
            return Err("symlink and reparse-point drag paths are rejected".into());
        }
        if expect_directory || component != path.as_path() {
            if !metadata.is_dir() {
                return Err("drag save target or ancestor is not a directory".into());
            }
        } else if !metadata.is_dir() && !metadata.is_file() {
            return Err("drag source must be a regular file or directory".into());
        }
    }
    Ok(path)
}

pub(crate) fn validate_drag_local_path(raw: &str) -> Result<PathBuf, String> {
    validate_companion_drag_path(raw, false)
}

pub(crate) fn validate_drag_save_dir(raw: &str) -> Result<PathBuf, String> {
    validate_companion_drag_path(raw, true)
}

// ============================================================================
// Service-side: CompanionDesktopDragHost & RemoteIncomingDrag
// ============================================================================

struct ActiveServiceDrop {
    bridge_id: u64,
    receive: Option<StreamDrop>,
    #[cfg(test)]
    save: Option<SaveDrop>,
    #[cfg(windows)]
    claim: Option<Box<dyn FnOnce() -> tokio_util::sync::DropGuard + Send>>,
    #[cfg(windows)]
    _claim_guard: Option<tokio_util::sync::DropGuard>,
    discard: Option<Box<dyn FnOnce() + Send>>,
    gesture: CancellationToken,
    cancel: CancellationToken,
    release_sent: Arc<AtomicBool>,
    release_pending: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
}

impl ActiveServiceDrop {
    fn finish(mut self, accepted: bool) {
        self.release_pending.store(false, Ordering::Release);
        self.finished.store(true, Ordering::Release);
        if !accepted && !self.release_sent.load(Ordering::Acquire) {
            self.gesture.cancel();
        }
        self.cancel.cancel();
        #[cfg(test)]
        let _ = self.save.take();
        #[cfg(windows)]
        {
            let _ = self.claim.take();
            let _ = self._claim_guard.take();
        }
        if !accepted {
            if let Some(discard) = self.discard.take() {
                discard();
            }
        } else {
            let _ = self.discard.take();
        }
    }
}

struct ServiceDragState {
    attached_bridge_id: Option<u64>,
    next_drop_id: u64,
    active_drops: HashMap<u64, ActiveServiceDrop>,
    outgoing_drags: HashMap<u64, CancellationToken>,
    desktop_input: Option<std::sync::Weak<NativeDesktopInput>>,
    #[cfg(test)]
    outgoing_capture: Option<Arc<CaptureQueue>>,
    #[cfg(test)]
    allow_in_process_file_io: bool,
}

impl ServiceDragState {
    fn new(_allow_in_process_file_io: bool) -> Self {
        Self {
            attached_bridge_id: None,
            next_drop_id: 1,
            active_drops: HashMap::new(),
            outgoing_drags: HashMap::new(),
            desktop_input: None,
            #[cfg(test)]
            outgoing_capture: None,
            #[cfg(test)]
            allow_in_process_file_io: _allow_in_process_file_io,
        }
    }
}

fn finish_service_drop(state: &Arc<Mutex<ServiceDragState>>, drop_id: u64, accepted: bool) {
    let removed = state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .active_drops
        .remove(&drop_id);
    if let Some(active) = removed {
        active.finish(accepted);
    }
}

fn finish_service_drop_for_bridge(
    state: &Arc<Mutex<ServiceDragState>>,
    bridge_id: u64,
    drop_id: u64,
    accepted: bool,
) {
    let removed = {
        let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
        if state.attached_bridge_id != Some(bridge_id) {
            None
        } else if state
            .active_drops
            .get(&drop_id)
            .is_some_and(|active| active.bridge_id == bridge_id)
        {
            state.active_drops.remove(&drop_id)
        } else {
            None
        }
    };
    if let Some(active) = removed {
        active.finish(accepted);
    }
}

struct ServiceDropPreparation {
    state: Arc<Mutex<ServiceDragState>>,
    conn: Arc<CollabConn>,
    drop_id: u64,
    started: bool,
    prepared: bool,
}

impl Drop for ServiceDropPreparation {
    fn drop(&mut self) {
        if !self.prepared {
            if self.started {
                let _ = self
                    .conn
                    .send_control_reliable(CollabControl::DragCancelDrop {
                        drop_id: self.drop_id,
                    });
            }
            finish_service_drop(&self.state, self.drop_id, false);
        }
    }
}

/// Service-side [`DesktopDragHost`] delegating OLE edge-drag and incoming
/// `DoDragDrop` sessions to the active Session N User Companion over Conn #3.
pub(crate) struct CompanionDesktopDragHost {
    hub: Arc<CollabHub>,
    state: Arc<Mutex<ServiceDragState>>,
}

impl CompanionDesktopDragHost {
    pub(crate) fn new(hub: Arc<CollabHub>) -> Arc<Self> {
        Arc::new(Self {
            hub,
            state: Arc::new(Mutex::new(ServiceDragState::new(cfg!(test)))),
        })
    }

    #[cfg(test)]
    pub(crate) fn new_fail_closed(hub: Arc<CollabHub>) -> Arc<Self> {
        Arc::new(Self {
            hub,
            state: Arc::new(Mutex::new(ServiceDragState::new(false))),
        })
    }

    pub(crate) fn bind_desktop_input(self: &Arc<Self>, desktop_input: Arc<NativeDesktopInput>) {
        let mut state = self.state.lock().unwrap();
        let attached = state.attached_bridge_id.is_some() && self.hub.active().is_some();
        state.desktop_input = Some(Arc::downgrade(&desktop_input));
        drop(state);
        desktop_input.set_drag_stream_adapter(self.clone());
        if attached {
            desktop_input.set_drag_host(Some(self.clone()));
        } else {
            desktop_input.set_drag_host(None);
        }
    }

    #[cfg(test)]
    pub(crate) fn set_outgoing_capture(&self, capture: Arc<CaptureQueue>) {
        self.state.lock().unwrap().outgoing_capture = Some(capture);
    }

    #[cfg(test)]
    fn save_for_in_process_fixture(
        &self,
        bridge_id: u64,
        drop_id: u64,
        req_id: u64,
        directory: &str,
        conn: &Arc<CollabConn>,
    ) {
        let save = validate_drag_path_syntax(directory).and_then(|directory| {
            let mut state = self.state.lock().unwrap();
            let entry = state
                .active_drops
                .get_mut(&drop_id)
                .filter(|active| active.bridge_id == bridge_id);
            entry
                .and_then(|active| active.save.take())
                .map(|save| (save, directory))
                .ok_or_else(|| "drop save callback unavailable".to_owned())
        });
        let (save, directory) = match save {
            Ok(save) => save,
            Err(reason) => {
                let _ = conn.send_control_reliable(CollabControl::DragDropSaveReply {
                    req_id,
                    result: Err(reason),
                });
                return;
            }
        };
        self.admit_save(
            conn,
            bridge_id,
            drop_id,
            req_id,
            save(directory).map_err(|error| error.to_string()),
        );
    }

    fn admit_save(
        &self,
        conn: &Arc<CollabConn>,
        bridge_id: u64,
        drop_id: u64,
        req_id: u64,
        result: Result<oneshot::Receiver<Result<(), String>>, String>,
    ) {
        let completion = match result {
            Err(error) => {
                finish_service_drop_for_bridge(&self.state, bridge_id, drop_id, false);
                conn.send_control_reliable(CollabControl::DragDropSaveReply {
                    req_id,
                    result: Err(error),
                });
                return;
            }
            Ok(completion) => completion,
        };
        // Release the control permit at admission. Files owns all waiting and
        // progress from here, including an outcome arriving after OLE returns.
        conn.send_control_reliable(CollabControl::DragDropSaveReply {
            req_id,
            result: Ok(()),
        });
        let state = self.state.clone();
        let conn = conn.clone();
        tokio::spawn(async move {
            let result = tokio::select! {
                biased;
                _ = conn.cancel_token().cancelled() => return,
                res = completion => res.unwrap_or_else(|_| Err("drop result unconfirmed".into())),
            };
            finish_service_drop_for_bridge(&state, bridge_id, drop_id, result.is_ok());
            let _ = conn
                .send_control(DragStreamControl::SaveFinished { drop_id, result }.encode())
                .await;
        });
    }

    fn forward_stream_selection(
        &self,
        bridge_id: u64,
        conn: &Arc<CollabConn>,
        id: u64,
        cursor: Point,
        delta: Point,
        descriptor: DragSelection,
    ) {
        let (desktop, live, source) = {
            let mut state = self.state.lock().unwrap();
            if state.attached_bridge_id != Some(bridge_id) {
                return;
            }
            if !descriptor.valid() {
                let _ =
                    conn.send_control_reliable(DragStreamControl::ReleaseSelection { id }.encode());
                warn!(
                    bridge_id,
                    "Conn #3 drag selection rejected: invalid descriptor"
                );
                return;
            }
            if state.outgoing_drags.contains_key(&id) {
                return;
            }
            if state.outgoing_drags.len() >= MAX_ACTIVE_DRAG_SESSIONS {
                let _ =
                    conn.send_control_reliable(DragStreamControl::ReleaseSelection { id }.encode());
                warn!(
                    bridge_id,
                    "Conn #3 drag selection rejected: too many active selections"
                );
                return;
            }
            let live = conn.cancel_token().child_token();
            state.outgoing_drags.insert(id, live.clone());
            let source = CompanionDragSelection {
                descriptor,
                source: Arc::new(RemoteDragSource(Arc::new(RemoteSelection {
                    conn: conn.clone(),
                    id,
                    state: self.state.clone(),
                }))),
            };
            #[cfg(test)]
            let capture = state.outgoing_capture.clone();
            let desktop = state
                .desktop_input
                .as_ref()
                .and_then(std::sync::Weak::upgrade);
            drop(state);
            #[cfg(test)]
            if let Some(capture) = capture {
                let _ = capture.push(Capture::FileDrag {
                    cursor,
                    delta,
                    source: FileDragSource::Companion(source),
                    live,
                });
                return;
            }
            (desktop, live, source)
        };
        if let Some(desktop) = desktop {
            let _ = desktop.push_file_drag(cursor, delta, FileDragSource::Companion(source), live);
        }
    }

    fn active_conn(&self) -> Option<(u64, Arc<CollabConn>)> {
        let attachment = self.hub.active()?;
        let conn = attachment.conn;
        let attached = self.state.lock().unwrap().attached_bridge_id;
        if attached == Some(conn.bridge_id()) && conn.is_open() {
            Some((conn.bridge_id(), conn))
        } else {
            None
        }
    }
}

/// Service-side [`IncomingDrag`] handle representing an active OLE `DoDragDrop`
/// session running inside the Session N User Companion.
pub(crate) struct RemoteIncomingDrag {
    state: Arc<Mutex<ServiceDragState>>,
    conn: Arc<CollabConn>,
    drop_id: u64,
    release_sent: Arc<AtomicBool>,
    release_pending: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
}

impl IncomingDrag for RemoteIncomingDrag {
    fn activate(&mut self) -> Result<(), ClientError> {
        let prepared = self
            .state
            .lock()
            .unwrap()
            .active_drops
            .get(&self.drop_id)
            .is_some_and(|active| {
                active.bridge_id == self.conn.bridge_id() && !active.cancel.is_cancelled()
            });
        if !prepared || !self.conn.is_open() {
            finish_service_drop(&self.state, self.drop_id, false);
            return Err(FILE_DRAG_UNAVAILABLE_ERROR.into());
        }
        self.conn
            .send_control_reliable(CollabControl::DragActivateDrop {
                drop_id: self.drop_id,
            })
            .then_some(())
            .ok_or_else(|| {
                finish_service_drop(&self.state, self.drop_id, false);
                ClientError::from(FILE_DRAG_UNAVAILABLE_ERROR)
            })
    }

    fn release(&self, point: Point, focus: &FocusStop) {
        let sent = focus.while_active(|| {
            let state = self.state.lock().unwrap();
            if !self.conn.is_open()
                || !state.active_drops.get(&self.drop_id).is_some_and(|active| {
                    active.bridge_id == self.conn.bridge_id() && !active.cancel.is_cancelled()
                })
            {
                return false;
            }
            if self.release_sent.swap(true, Ordering::AcqRel) {
                return true;
            }
            self.release_pending.store(true, Ordering::Release);
            if !self.conn.send_control_reliable(CollabControl::DragRelease {
                drop_id: self.drop_id,
                point,
            }) {
                self.release_sent.store(false, Ordering::Release);
                self.release_pending.store(false, Ordering::Release);
                return false;
            }
            true
        });
        if sent != Some(true) {
            finish_service_drop(&self.state, self.drop_id, false);
        }
    }

    fn release_pending(&self) -> bool {
        self.release_pending.load(Ordering::Acquire)
    }
}

impl Drop for RemoteIncomingDrag {
    fn drop(&mut self) {
        if !self.finished.load(Ordering::Acquire) && !self.release_sent.load(Ordering::Acquire) {
            let _ = self
                .conn
                .send_control_reliable(CollabControl::DragCancelDrop {
                    drop_id: self.drop_id,
                });
            finish_service_drop(&self.state, self.drop_id, false);
        }
    }
}

impl DesktopDragHost for CompanionDesktopDragHost {
    fn prepare_drop(
        &self,
        selection: DragSelection,
        focus: CancellationToken,
        callbacks: DropCallbacks,
    ) -> PrepareDrop {
        self.prepare(selection, focus, callbacks, None)
    }

    fn arm_drag_edge(&self, cursor: Point, delta: Point) {
        if let Some((_bridge_id, conn)) = self.active_conn() {
            conn.set_drag_edge(Some((cursor, delta)));
        }
    }

    fn clear_drag_edge(&self) {
        if let Some((_bridge_id, conn)) = self.active_conn() {
            conn.set_drag_edge(None);
        }
    }
}

impl DragStreamAdapter for CompanionDesktopDragHost {
    fn prepare_streamed_drop(
        &self,
        selection: DragSelection,
        focus: CancellationToken,
        callbacks: DropCallbacks,
        receive: StreamDrop,
    ) -> PrepareDrop {
        self.prepare(selection, focus, callbacks, Some(receive))
    }
}

impl CompanionDesktopDragHost {
    fn prepare(
        &self,
        selection: DragSelection,
        focus: CancellationToken,
        callbacks: DropCallbacks,
        receive: Option<StreamDrop>,
    ) -> PrepareDrop {
        let Some((bridge_id, conn)) = self.active_conn() else {
            (callbacks.discard)();
            return Box::pin(async move { Err(FILE_DRAG_UNAVAILABLE_ERROR.into()) });
        };

        let release_pending = Arc::new(AtomicBool::new(false));
        let release_sent = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let drop_cancel = focus.child_token();
        let drop_id = {
            let mut state = self.state.lock().unwrap();
            if state.attached_bridge_id != Some(bridge_id) {
                drop(state);
                (callbacks.discard)();
                return Box::pin(async move { Err(FILE_DRAG_UNAVAILABLE_ERROR.into()) });
            }
            let id = state.next_drop_id;
            state.next_drop_id = state.next_drop_id.wrapping_add(1).max(1);
            let DropCallbacks {
                save: _save,
                #[cfg(windows)]
                claim,
                discard,
            } = callbacks;
            state.active_drops.insert(
                id,
                ActiveServiceDrop {
                    bridge_id,
                    receive,
                    #[cfg(test)]
                    save: Some(_save),
                    #[cfg(windows)]
                    claim: Some(claim),
                    #[cfg(windows)]
                    _claim_guard: None,
                    discard: Some(discard),
                    gesture: focus.clone(),
                    cancel: drop_cancel.clone(),
                    release_sent: release_sent.clone(),
                    release_pending: release_pending.clone(),
                    finished: finished.clone(),
                },
            );
            id
        };

        let preparation = ServiceDropPreparation {
            state: self.state.clone(),
            conn,
            drop_id,
            started: false,
            prepared: false,
        };
        let wire_selection = CollabDragSelection::from(&selection);
        Box::pin(async move {
            let mut preparation = preparation;
            preparation.started = true;
            let conn = preparation.conn.clone();
            let call_fut = conn.call(
                move |req_id| CollabControl::DragPrepareDrop {
                    req_id,
                    drop_id,
                    selection: wire_selection,
                },
                DRAG_RPC_TIMEOUT,
            );
            let reply = tokio::select! {
                biased;
                _ = drop_cancel.cancelled() => {
                    return Err("file drag cancelled before preparation completed".into());
                }
                res = call_fut => res,
            };
            match reply {
                Ok(CollabControl::DragPrepareDropReply { result: Ok(()), .. }) => {
                    if drop_cancel.is_cancelled() || !conn.is_open() {
                        return Err(FILE_DRAG_UNAVAILABLE_ERROR.into());
                    }
                    preparation.prepared = true;
                    let state = preparation.state.clone();
                    // Watch `focus` cancellation; if focus ends while not releasing,
                    // cancel the Companion OLE drag and clean up unclaimed drop callbacks.
                    let watch_state = state.clone();
                    let watch_conn = conn.clone();
                    let watch_release = release_sent.clone();
                    let watch_finished = finished.clone();
                    let watch_cancel = drop_cancel.clone();
                    tokio::spawn(async move {
                        watch_cancel.cancelled().await;
                        if !watch_finished.load(Ordering::Acquire)
                            && !watch_release.load(Ordering::Acquire)
                        {
                            let _ = watch_conn
                                .send_control_reliable(CollabControl::DragCancelDrop { drop_id });
                            finish_service_drop(&watch_state, drop_id, false);
                        }
                    });
                    Ok(Box::new(RemoteIncomingDrag {
                        state,
                        conn,
                        drop_id,
                        release_sent,
                        release_pending,
                        finished,
                    }) as Box<dyn IncomingDrag>)
                }
                Ok(CollabControl::DragPrepareDropReply {
                    result: Err(reason),
                    ..
                }) => {
                    // The companion already rejected this ID.
                    preparation.started = false;
                    Err(reason.into())
                }
                Ok(_) => Err("unexpected protocol reply to DragPrepareDrop".into()),
                Err(_) => Err(FILE_DRAG_UNAVAILABLE_ERROR.into()),
            }
        })
    }
}

impl CollabSubsystemHandler for CompanionDesktopDragHost {
    fn capabilities(&self) -> &'static [&'static str] {
        &[CAP_FILE_DRAG_V1]
    }

    fn on_attach(&self, attachment: &CollabAttachment) {
        if !attachment
            .conn
            .capabilities()
            .iter()
            .any(|cap| cap == CAP_FILE_DRAG_V1)
        {
            return;
        }
        let mut state = self.state.lock().unwrap();
        state.attached_bridge_id = Some(attachment.bridge_id);
        drop(state);
    }

    fn on_detach(&self, bridge_id: u64, _reason: &str) {
        let (desktop_input, outgoing, drops) = {
            let mut state = self.state.lock().unwrap();
            if state.attached_bridge_id != Some(bridge_id) {
                return;
            }
            state.attached_bridge_id = None;
            let desktop_input = state
                .desktop_input
                .as_ref()
                .and_then(std::sync::Weak::upgrade);
            let outgoing: Vec<CancellationToken> = state
                .outgoing_drags
                .drain()
                .map(|(_, token)| token)
                .collect();
            let drops: Vec<ActiveServiceDrop> =
                state.active_drops.drain().map(|(_, drop)| drop).collect();
            (desktop_input, outgoing, drops)
        };

        for token in outgoing {
            token.cancel();
        }
        for active in &drops {
            active.gesture.cancel();
        }
        // Removing the host ends the generation's owned DesktopInput focus,
        // including a drag still negotiating prepare/commit.
        if let Some(desktop_input) = desktop_input {
            desktop_input.set_drag_host(None);
        }
        for active in drops {
            active.finish(false);
        }
    }

    fn handle_message(
        self: Arc<Self>,
        bridge_id: u64,
        conn: &Arc<CollabConn>,
        message: &CollabControl,
    ) -> bool {
        match message {
            CollabControl::DragSelectionRejected { reason } => {
                if self.state.lock().unwrap().attached_bridge_id == Some(bridge_id) {
                    warn!(bridge_id, %reason, "Conn #3 companion rejected the drag selection");
                }
                true
            }
            CollabControl::DragReleaseResolved { drop_id } => {
                let state = self.state.lock().unwrap();
                if let Some(active) = state.active_drops.get(drop_id)
                    && active.bridge_id == bridge_id
                    && active.release_sent.load(Ordering::Acquire)
                {
                    active.release_pending.store(false, Ordering::Release);
                }
                true
            }
            CollabControl::Extension {
                kind, payload_json, ..
            } if kind == DRAG_STREAM_KIND => {
                if let Ok(DragStreamControl::Selected {
                    id,
                    cursor,
                    delta,
                    selection,
                }) = serde_json::from_str(payload_json)
                {
                    self.forward_stream_selection(
                        bridge_id,
                        conn,
                        id,
                        cursor,
                        delta,
                        selection.into(),
                    );
                }
                true
            }
            CollabControl::DragEdgeEntered {
                drag_selection_id,
                cursor,
                delta,
                paths,
            } => {
                // LocalPaths cannot cross into the native member sender: it
                // would reopen them in Session 0. Only the in-memory fixture
                // has a capture sink for this legacy control frame.
                #[cfg(not(test))]
                {
                    let _ = (cursor, delta, paths);
                    if self.state.lock().unwrap().attached_bridge_id == Some(bridge_id) {
                        debug!(
                            bridge_id,
                            drag_selection_id, "Conn #3 drag source relay unavailable"
                        );
                    }
                }
                #[cfg(test)]
                {
                    let mut state = self.state.lock().unwrap();
                    if state.attached_bridge_id != Some(bridge_id)
                        || !state.allow_in_process_file_io
                    {
                        return true;
                    }
                    let Some(capture) = state.outgoing_capture.clone() else {
                        return true;
                    };
                    let Ok(paths) = paths
                        .iter()
                        .map(|path| validate_drag_path_syntax(path))
                        .collect::<Result<Vec<_>, _>>()
                    else {
                        return true;
                    };
                    if paths.is_empty() {
                        return true;
                    }
                    let live = conn.cancel_token().child_token();
                    if let Some(prior) = state
                        .outgoing_drags
                        .insert(*drag_selection_id, live.clone())
                    {
                        prior.cancel();
                    }
                    drop(state);
                    let _ = capture.push(Capture::FileDrag {
                        cursor: *cursor,
                        delta: *delta,
                        source: FileDragSource::LocalPaths(paths),
                        live,
                    });
                }
                true
            }
            CollabControl::DragEdgeCancelled { drag_selection_id } => {
                let token = {
                    let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if state.attached_bridge_id != Some(bridge_id) {
                        None
                    } else {
                        state.outgoing_drags.remove(drag_selection_id)
                    }
                };
                if let Some(token) = token {
                    token.cancel();
                }
                true
            }
            CollabControl::DragDropClaim { req_id, drop_id } => {
                let req_id = *req_id;
                let drop_id = *drop_id;
                let result = {
                    let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if state.attached_bridge_id != Some(bridge_id) {
                        Err(FILE_DRAG_UNAVAILABLE_ERROR.to_string())
                    } else if let Some(active) = state
                        .active_drops
                        .get_mut(&drop_id)
                        .filter(|active| active.bridge_id == bridge_id)
                    {
                        #[cfg(windows)]
                        if let Some(claim) = active.claim.take() {
                            active._claim_guard = Some(claim());
                        }
                        let _ = active;
                        Ok(())
                    } else {
                        Err("unknown or already ended drop_id".to_string())
                    }
                };
                let _ = conn
                    .send_control_reliable(CollabControl::DragDropClaimReply { req_id, result });
                true
            }
            CollabControl::DragDropSave {
                req_id,
                drop_id,
                directory,
            } => {
                let req_id = *req_id;
                let drop_id = *drop_id;
                if self.state.lock().unwrap().attached_bridge_id != Some(bridge_id) {
                    let _ = conn.send_control_reliable(CollabControl::DragDropSaveReply {
                        req_id,
                        result: Err(FILE_DRAG_UNAVAILABLE_ERROR.into()),
                    });
                    return true;
                }

                let receiver = self
                    .state
                    .lock()
                    .unwrap()
                    .active_drops
                    .get_mut(&drop_id)
                    .filter(|active| active.bridge_id == bridge_id)
                    .and_then(|active| active.receive.take());
                if let Some(receive) = receiver {
                    let result = receive(Arc::new(RemoteDropStorage {
                        conn: conn.clone(),
                        drop_id,
                    }))
                    .map_err(|error| error.to_string());
                    self.admit_save(conn, bridge_id, drop_id, req_id, result);
                    return true;
                }

                #[cfg(test)]
                if self.state.lock().unwrap().allow_in_process_file_io {
                    self.save_for_in_process_fixture(bridge_id, drop_id, req_id, directory, conn);
                    return true;
                }

                let _ = directory;
                finish_service_drop_for_bridge(&self.state, bridge_id, drop_id, false);
                let _ = conn.send_control_reliable(CollabControl::DragDropSaveReply {
                    req_id,
                    result: Err(SERVICE_DRAG_FILE_IO_UNAVAILABLE.into()),
                });
                true
            }
            CollabControl::DragDropDiscard { drop_id } => {
                finish_service_drop_for_bridge(&self.state, bridge_id, *drop_id, false);
                true
            }
            CollabControl::DragDropEnded { drop_id, accepted } => {
                finish_service_drop_for_bridge(&self.state, bridge_id, *drop_id, *accepted);
                true
            }
            _ => false,
        }
    }
}

/// Helper to bind [`CompanionDesktopDragHost`] to [`CollabHub`] AND
/// automatically re-attach `desktop_input.set_drag_host(Some(host))` on every
/// Conn #3 attach (and clear it immediately on detach).
pub(crate) struct DragHostAttachAdapter {
    host: Arc<CompanionDesktopDragHost>,
    desktop_input: Arc<NativeDesktopInput>,
}

impl DragHostAttachAdapter {
    pub(crate) fn new(
        host: Arc<CompanionDesktopDragHost>,
        desktop_input: Arc<NativeDesktopInput>,
    ) -> Arc<Self> {
        host.bind_desktop_input(desktop_input.clone());
        Arc::new(Self {
            host,
            desktop_input,
        })
    }
}

impl CollabSubsystemHandler for DragHostAttachAdapter {
    fn capabilities(&self) -> &'static [&'static str] {
        &[CAP_FILE_DRAG_V1]
    }

    fn on_attach(&self, attachment: &CollabAttachment) {
        self.host.on_attach(attachment);
        if self.host.active_conn().is_some() {
            self.desktop_input.set_drag_host(Some(self.host.clone()));
        }
    }

    fn on_detach(&self, bridge_id: u64, reason: &str) {
        self.host.on_detach(bridge_id, reason);
    }

    fn handle_message(
        self: Arc<Self>,
        bridge_id: u64,
        conn: &Arc<CollabConn>,
        message: &CollabControl,
    ) -> bool {
        self.host.clone().handle_message(bridge_id, conn, message)
    }
}

// ============================================================================
// Companion-side: CompanionDragBackend & CompanionDragRunner
// ============================================================================

/// Platform or test OLE drag backend owned by the Session N User Companion.
pub(crate) trait CompanionDragBackend: Send + Sync {
    fn input_desktop_active(&self) -> bool {
        true
    }

    fn arm_drag_edge(&self, cursor: Point, delta: Point);
    fn clear_drag_edge(&self);
    fn prepare_drop(
        &self,
        selection: DragSelection,
        focus: CancellationToken,
        callbacks: DropCallbacks,
    ) -> PrepareDrop;
}

/// Real Windows Session N Companion drag backend bridging to `crate::windows_file_drag`.
#[cfg(windows)]
pub(crate) struct WindowsCompanionDragBackend {
    edge_thread: crate::windows_file_drag::EdgeTargetThread,
    events: Arc<CaptureQueue>,
}

#[cfg(windows)]
impl WindowsCompanionDragBackend {
    pub(crate) fn start() -> std::io::Result<Arc<Self>> {
        let events = Arc::new(CaptureQueue::default());
        let edge_thread = crate::windows_file_drag::EdgeTargetThread::start(events.clone())?;
        Ok(Arc::new(Self {
            edge_thread,
            events,
        }))
    }

    pub(crate) fn events(&self) -> Arc<CaptureQueue> {
        self.events.clone()
    }
}

#[cfg(windows)]
impl CompanionDragBackend for WindowsCompanionDragBackend {
    fn input_desktop_active(&self) -> bool {
        crate::windows_desktop_input::interactive()
    }

    fn arm_drag_edge(&self, cursor: Point, delta: Point) {
        self.edge_thread.arm(cursor, delta);
    }

    fn clear_drag_edge(&self) {
        self.edge_thread.clear();
    }

    fn prepare_drop(
        &self,
        selection: DragSelection,
        focus: CancellationToken,
        callbacks: DropCallbacks,
    ) -> PrepareDrop {
        Box::pin(async move {
            let incoming = crate::windows_file_drag::Incoming::prepare(
                selection,
                focus,
                callbacks,
                Duration::from_secs(5),
            )
            .await?;
            Ok(Box::new(incoming) as Box<dyn IncomingDrag>)
        })
    }
}

type CompanionIncoming = Arc<Mutex<Box<dyn IncomingDrag>>>;

struct CompanionDropEntry {
    focus: FocusStop,
    token: CancellationToken,
    incoming: Option<CompanionIncoming>,
    selection: DragSelection,
    resolved: bool,
    destination: Option<PathBuf>,
    completion: Option<oneshot::Sender<Result<(), String>>>,
    opened: HashSet<String>,
}

impl CompanionDropEntry {
    fn cancel(self) {
        self.token.cancel();
        self.focus
            .end(crate::desktop_input::DesktopInputEndReason::Disconnected);
    }
}

#[derive(Default)]
struct CompanionDrops {
    active: HashMap<u64, CompanionDropEntry>,
    pending_cancels: VecDeque<u64>,
    finished: VecDeque<u64>,
    closed: bool,
}

impl CompanionDrops {
    fn begin(&mut self, drop_id: u64, entry: CompanionDropEntry) -> Result<(), &'static str> {
        if self.closed {
            return Err(FILE_DRAG_UNAVAILABLE_ERROR);
        }
        if let Some(position) = self.pending_cancels.iter().position(|&id| id == drop_id) {
            self.pending_cancels.remove(position);
            self.record_finished(drop_id);
            return Err("file drag cancelled before preparation");
        }
        if self.active.contains_key(&drop_id) || self.finished.contains(&drop_id) {
            return Err("duplicate drag drop ID");
        }
        if self.active.len() == MAX_ACTIVE_DRAG_SESSIONS {
            return Err("too many active file drops");
        }
        self.active.insert(drop_id, entry);
        Ok(())
    }

    fn record_finished(&mut self, drop_id: u64) {
        if self.finished.len() == COLLAB_MAX_INFLIGHT_RPCS {
            self.finished.pop_front();
        }
        self.finished.push_back(drop_id);
    }

    fn finish(&mut self, drop_id: u64) -> Option<CompanionDropEntry> {
        let entry = self.active.remove(&drop_id)?;
        self.record_finished(drop_id);
        Some(entry)
    }

    fn cancel(&mut self, drop_id: u64) -> Result<Option<CompanionDropEntry>, ()> {
        if let Some(entry) = self.finish(drop_id) {
            return Ok(Some(entry));
        }
        if self.closed
            || self.finished.contains(&drop_id)
            || self.pending_cancels.contains(&drop_id)
        {
            return Ok(None);
        }
        if self.pending_cancels.len() == COLLAB_MAX_INFLIGHT_RPCS {
            // Evicting a pending cancellation could resurrect a cancelled drag.
            return Err(());
        }
        self.pending_cancels.push_back(drop_id);
        Ok(None)
    }
}

fn finish_companion_drop(drops: &Mutex<CompanionDrops>, drop_id: u64) -> bool {
    let removed = drops.lock().unwrap().finish(drop_id);
    if let Some(entry) = removed {
        // An OLE callback may re-enter this runner while dropping the handle.
        entry.cancel();
        true
    } else {
        false
    }
}

/// Companion-side drag runner bridging local OLE edge drag & incoming
/// `DoDragDrop` to the Session 0 Service over Conn #3.
pub(crate) struct CompanionDragRunner {
    conn: Arc<CollabConn>,
    backend: Arc<dyn CompanionDragBackend>,
    drops: Arc<Mutex<CompanionDrops>>,
    next_selection_id: AtomicU64,
    selections: Mutex<HashMap<u64, PinnedSelection>>,
    selection_slots: Arc<Semaphore>,
    source_slots: Arc<Semaphore>,
}

struct PinnedSelection {
    files: Vec<Arc<InteractiveDragSource>>,
    _slot: tokio::sync::OwnedSemaphorePermit,
}

impl CompanionDragRunner {
    pub(crate) fn new(conn: Arc<CollabConn>, backend: Arc<dyn CompanionDragBackend>) -> Arc<Self> {
        Arc::new(Self {
            conn,
            backend,
            drops: Arc::new(Mutex::new(CompanionDrops::default())),
            next_selection_id: AtomicU64::new(1),
            selections: Mutex::default(),
            selection_slots: Arc::new(Semaphore::new(MAX_ACTIVE_DRAG_SESSIONS)),
            source_slots: Arc::new(Semaphore::new(COLLAB_MAX_INFLIGHT_RPCS)),
        })
    }

    #[cfg(test)]
    pub(crate) fn active_drop_count(&self) -> usize {
        self.drops.lock().unwrap().active.len()
    }

    /// Fixture for the legacy, path-only notification.
    #[cfg(test)]
    pub(crate) async fn emit_edge_entered(
        &self,
        cursor: Point,
        delta: Point,
        paths: Vec<PathBuf>,
        live: CancellationToken,
    ) -> Result<u64, ClientError> {
        let drag_selection_id = self.next_selection_id.fetch_add(1, Ordering::Relaxed);
        let wire_paths: Vec<String> = paths
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        self.conn
            .send_control(CollabControl::DragEdgeEntered {
                drag_selection_id,
                cursor,
                delta,
                paths: wire_paths,
            })
            .await
            .map_err(|e| ClientError::from(e.to_string()))?;

        self.watch_edge(drag_selection_id, live);
        Ok(drag_selection_id)
    }

    pub(super) async fn emit_stream_selection(
        &self,
        cursor: Point,
        delta: Point,
        paths: Vec<PathBuf>,
        live: CancellationToken,
    ) -> Result<u64, ClientError> {
        if paths.is_empty() {
            return Err(FileError::InvalidFile.into());
        }
        let slot = self
            .selection_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| FileError::Busy)?;
        let cancel_open = self.conn.cancel_token().child_token();
        let _cancel_on_drop = cancel_open.clone().drop_guard();
        let open = tokio::task::spawn_blocking(move || {
            InteractiveDragSource::preflight(&paths, SELECTION_METADATA_LIMIT)?;
            let mut remaining = drag_metadata_budget(&paths)?;
            let mut items = Vec::with_capacity(paths.len());
            let mut files = Vec::with_capacity(paths.len());
            let mut remaining_preview = 4096;
            for path in paths {
                let raw = path.to_str().ok_or("drag path is not valid Unicode")?;
                let path = validate_drag_local_path(raw)?;
                if cancel_open.is_cancelled() {
                    return Err(FileError::Cancelled.into());
                }
                let (mut descriptor, source) = InteractiveDragSource::select(&path, &cancel_open)?;
                let preview = descriptor.preview.take();
                let required = serde_json::to_vec(&descriptor)?.len();
                let reserved = drag_root_minimum(&descriptor.name);
                remaining = remaining
                    .checked_sub(required.saturating_sub(reserved))
                    .ok_or("drag selection metadata too large")?;
                descriptor.preview = preview;
                if let Some(preview) = &descriptor.preview {
                    if preview.len() > remaining_preview {
                        descriptor.preview = None;
                    } else {
                        remaining_preview -= preview.len();
                    }
                }
                files.push(Arc::new(source));
                items.push(descriptor);
            }
            Ok::<_, ClientError>((
                DragSelection { items },
                PinnedSelection { files, _slot: slot },
            ))
        });
        let (mut descriptor, files) = tokio::select! {
            biased;
            _ = live.cancelled() => return Err(FileError::Cancelled.into()),
            _ = self.conn.cancel_token().cancelled() => return Err(FILE_DRAG_UNAVAILABLE_ERROR.into()),
            result = open => result??,
        };
        if !descriptor.valid() {
            return Err(FileError::InvalidFile.into());
        }
        if serde_json::to_vec(&descriptor)?.len() > SELECTION_METADATA_LIMIT {
            for item in &mut descriptor.items {
                item.preview = None;
            }
            if serde_json::to_vec(&descriptor)?.len() > SELECTION_METADATA_LIMIT {
                return Err("drag selection metadata too large".into());
            }
        }
        let id = self.next_selection_id.fetch_add(1, Ordering::Relaxed);
        {
            let mut selections = self.selections.lock().unwrap();
            if self.selection_slots.is_closed() || live.is_cancelled() || !self.conn.is_open() {
                return Err(FileError::Cancelled.into());
            }
            selections.insert(id, files);
        }
        let message = DragStreamControl::Selected {
            id,
            cursor,
            delta,
            selection: (&descriptor).into(),
        };
        if let Err(error) = self.conn.send_control(message.encode()).await {
            self.selections.lock().unwrap().remove(&id);
            return Err(error.into());
        }
        self.watch_edge(id, live);
        Ok(id)
    }

    fn watch_edge(&self, drag_selection_id: u64, live: CancellationToken) {
        let conn = self.conn.clone();
        tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = conn.cancel_token().cancelled() => {}
                _ = live.cancelled() => {
                    let _ = conn.send_control_reliable(CollabControl::DragEdgeCancelled {
                        drag_selection_id,
                    });
                }
            }
        });
    }

    /// Spawns a forwarder task draining `Capture::FileDrag` events from a local
    /// `CaptureQueue` (e.g. `WindowsCompanionDragBackend::events()`).
    pub(crate) fn spawn_capture_forwarder(
        self: &Arc<Self>,
        capture: Arc<CaptureQueue>,
    ) -> tokio::task::JoinHandle<()> {
        let runner = self.clone();
        tokio::spawn(async move {
            loop {
                let event = tokio::select! {
                    biased;
                    _ = runner.conn.cancel_token().cancelled() => break,
                    event = capture.recv() => event,
                };
                if let Capture::FileDrag {
                    cursor,
                    delta,
                    source: FileDragSource::LocalPaths(paths),
                    live,
                } = event
                {
                    if let Err(error) = runner
                        .emit_stream_selection(cursor, delta, paths, live.clone())
                        .await
                        && !live.is_cancelled()
                        && runner.conn.is_open()
                    {
                        let _ = runner
                            .conn
                            .send_control(CollabControl::DragSelectionRejected {
                                reason: error.to_string(),
                            })
                            .await;
                    }
                }
            }
        })
    }

    /// Handles one inbound Service -> Companion FileDrag control message.
    /// Returns `true` if handled, `false` if it belongs to another subsystem.
    pub(crate) async fn handle_control(self: &Arc<Self>, control: CollabControl) -> bool {
        match control {
            CollabControl::Extension {
                kind, payload_json, ..
            } if kind == DRAG_STREAM_KIND => {
                match serde_json::from_str(&payload_json) {
                    Ok(DragStreamControl::SaveFinished { drop_id, result }) => {
                        let done = self
                            .drops
                            .lock()
                            .unwrap()
                            .active
                            .get_mut(&drop_id)
                            .and_then(|entry| entry.completion.take());
                        if let Some(done) = done {
                            let _ = done.send(result);
                        }
                    }
                    Ok(DragStreamControl::Read {
                        id,
                        index,
                        entry,
                        offset,
                        stream,
                    }) => {
                        self.serve_drag_read(id, index, entry, offset, stream);
                    }
                    Ok(DragStreamControl::Manifest { id, index, stream }) => {
                        self.serve_drag_manifest(id, index, stream);
                    }
                    Ok(DragStreamControl::ReleaseSelection { id }) => {
                        self.selections.lock().unwrap().remove(&id);
                    }
                    Ok(DragStreamControl::Write {
                        drop_id,
                        stream,
                        offer,
                    }) => {
                        self.serve_drag_write(drop_id, stream, offer);
                    }
                    _ => {}
                }
                true
            }
            CollabControl::DragArmEdge { cursor, delta } => {
                if self.backend.input_desktop_active() {
                    self.backend.arm_drag_edge(cursor, delta);
                } else {
                    self.backend.clear_drag_edge();
                }
                true
            }
            CollabControl::DragClearEdge => {
                self.backend.clear_drag_edge();
                true
            }
            CollabControl::DragPrepareDrop {
                req_id,
                drop_id,
                selection,
            } => {
                if !self.backend.input_desktop_active() {
                    let _ = self
                        .conn
                        .send_control(CollabControl::DragPrepareDropReply {
                            req_id,
                            result: Err("the Default input desktop is not active".into()),
                        })
                        .await;
                    return true;
                }
                let selection = DragSelection::from(selection);
                let focus_token = self.conn.cancel_token().child_token();
                let begin = self.drops.lock().unwrap().begin(
                    drop_id,
                    CompanionDropEntry {
                        focus: FocusStop::new_for_agent(),
                        token: focus_token.clone(),
                        incoming: None,
                        selection: selection.clone(),
                        resolved: false,
                        destination: None,
                        completion: None,
                        opened: HashSet::new(),
                    },
                );
                if let Err(error) = begin {
                    let _ = self
                        .conn
                        .send_control(CollabControl::DragPrepareDropReply {
                            req_id,
                            result: Err(error.to_owned()),
                        })
                        .await;
                    return true;
                }
                self.watch_drop_desktop(drop_id, focus_token.clone());
                let this = self.clone();
                tokio::spawn(async move {
                    let callbacks = this.drop_callbacks(drop_id, &focus_token);
                    let prepare =
                        this.backend
                            .prepare_drop(selection, focus_token.clone(), callbacks);
                    let prepared = tokio::select! {
                        biased;
                        _ = focus_token.cancelled() => Err("file drag cancelled during preparation".to_owned()),
                        result = tokio::time::timeout(DRAG_RPC_TIMEOUT, prepare) => match result {
                            Ok(result) => result.map_err(|error| error.to_string()),
                            Err(_) => Err("file drag preparation timed out".to_owned()),
                        },
                    };
                    let result = match prepared {
                        Ok(incoming) => {
                            let mut drops = this.drops.lock().unwrap();
                            if let Some(entry) = drops.active.get_mut(&drop_id)
                                && !focus_token.is_cancelled()
                            {
                                entry.incoming = Some(Arc::new(Mutex::new(incoming)));
                                Ok(())
                            } else {
                                drop(drops);
                                drop(incoming);
                                finish_companion_drop(&this.drops, drop_id);
                                Err("file drag cancelled during preparation".to_owned())
                            }
                        }
                        Err(error) => {
                            finish_companion_drop(&this.drops, drop_id);
                            Err(error)
                        }
                    };
                    let _ = this
                        .conn
                        .send_control(CollabControl::DragPrepareDropReply { req_id, result })
                        .await;
                });
                true
            }
            CollabControl::DragActivateDrop { drop_id } => {
                let activated = self.backend.input_desktop_active()
                    && self
                        .incoming(drop_id)
                        .is_some_and(|(_, incoming)| incoming.lock().unwrap().activate().is_ok());
                if !activated && finish_companion_drop(&self.drops, drop_id) {
                    let _ = self
                        .conn
                        .send_control_reliable(CollabControl::DragDropEnded {
                            drop_id,
                            accepted: false,
                        });
                }
                true
            }
            CollabControl::DragRelease { drop_id, point } => {
                if !self.backend.input_desktop_active() {
                    self.cancel_unresolved_drop(drop_id);
                } else if let Some((focus, incoming)) = self.incoming(drop_id) {
                    incoming.lock().unwrap().release(point, &focus);
                }
                true
            }
            CollabControl::DragCancelDrop { drop_id } => {
                let cancelled = self.drops.lock().unwrap().cancel(drop_id);
                match cancelled {
                    Ok(Some(entry)) => entry.cancel(),
                    Ok(None) => {}
                    Err(()) => self.conn.close("drag_pending_cancel_limit"),
                }
                true
            }
            _ => false,
        }
    }

    fn selected_source(&self, id: u64, index: usize) -> Option<Arc<InteractiveDragSource>> {
        self.selections
            .lock()
            .unwrap()
            .get(&id)?
            .files
            .get(index)
            .cloned()
    }

    fn serve_drag_read(
        &self,
        id: u64,
        index: usize,
        entry: Option<u64>,
        mut offset: u64,
        stream: u64,
    ) {
        let Ok(sender) = self.conn.open_outgoing_stream(
            stream,
            BinaryChannelKind::FileChunk,
            FileChunkSubkind::SendRead as u8,
        ) else {
            return;
        };
        let Ok(slot) = self.source_slots.clone().try_acquire_owned() else {
            sender.reject(FileError::Busy.to_string());
            return;
        };
        let source = self.selected_source(id, index);
        tokio::spawn(async move {
            let _slot = slot;
            let result = async {
                let source = source.ok_or_else(|| FileError::UnknownTask.to_string())?;
                let (size, mut reader) = source
                    .open(entry)
                    .await
                    .map_err(|error| error.to_string())?;
                if offset > size {
                    return Err(FileError::SourceFailed.to_string());
                }
                while offset < size {
                    let length = (size - offset).min(COLLAB_CHUNK_MAX_PAYLOAD as u64) as usize;
                    let bytes = reader
                        .read_at(offset, length)
                        .await
                        .map_err(|error| error.to_string())?;
                    sender
                        .send_chunk(offset, &bytes)
                        .await
                        .map_err(|error| error.to_string())?;
                    offset += length as u64;
                }
                Ok(())
            }
            .await;
            let _ = sender.finish(result.err()).await;
        });
    }

    fn serve_drag_manifest(&self, id: u64, index: usize, stream: u64) {
        let Ok(sender) = self.conn.open_outgoing_stream(
            stream,
            BinaryChannelKind::FileChunk,
            FileChunkSubkind::SendRead as u8,
        ) else {
            return;
        };
        let Ok(slot) = self.source_slots.clone().try_acquire_owned() else {
            sender.reject(FileError::Busy.to_string());
            return;
        };
        let source = self.selected_source(id, index);
        tokio::spawn(async move {
            let _slot = slot;
            let result = async {
                let entries = source
                    .as_ref()
                    .and_then(|source| source.manifest())
                    .ok_or_else(|| FileError::UnknownTask.to_string())?;
                const MANIFEST_BATCH: usize = 128;
                for (index, entries) in entries.chunks(MANIFEST_BATCH).enumerate() {
                    let data = serde_json::to_vec(entries).map_err(|error| error.to_string())?;
                    sender
                        .send_chunk((index * MANIFEST_BATCH) as u64, &data)
                        .await
                        .map_err(|error| error.to_string())?;
                }
                Ok(())
            }
            .await;
            let _ = sender.finish(result.err()).await;
        });
    }

    fn serve_drag_write(&self, drop_id: u64, stream: u64, offer: FileOffer) {
        let Ok(reply) = self.conn.open_outgoing_stream(
            stream,
            BinaryChannelKind::FileChunk,
            FileChunkSubkind::SendRead as u8,
        ) else {
            return;
        };
        let target = {
            let mut drops = self.drops.lock().unwrap();
            drops.active.get_mut(&drop_id).and_then(|drop| {
                let directory = drop.destination.as_ref()?;
                if !offer.selected_destination
                    || offer.validate().is_err()
                    || !drop.selection.items.iter().any(|item| {
                        item.id == offer.id
                            && item.name == offer.name
                            && item.size == offer.size
                            && item.tree_entries == offer.tree_entries
                    })
                    || !drop.opened.insert(offer.id.clone())
                {
                    return None;
                }
                Some((directory.clone(), drop.token.clone()))
            })
        };
        let Some((directory, cancel)) = target else {
            drop(reply);
            return;
        };
        let Ok(reader) = self.conn.register_incoming_stream(
            stream,
            BinaryChannelKind::FileChunk,
            FileChunkSubkind::ReceiveWrite as u8,
        ) else {
            return;
        };
        tokio::spawn(async move {
            let result = receive_drop_body(directory, &offer, reader, &reply, &cancel).await;
            let _ = reply.finish(result.err()).await;
        });
    }

    fn incoming(&self, drop_id: u64) -> Option<(FocusStop, CompanionIncoming)> {
        let drops = self.drops.lock().unwrap();
        let entry = drops.active.get(&drop_id)?;
        Some((entry.focus.clone(), entry.incoming.clone()?))
    }

    fn watch_drop_desktop(self: &Arc<Self>, drop_id: u64, gesture: CancellationToken) {
        let runner = self.clone();
        tokio::spawn(async move {
            let mut desktop = tokio::time::interval(Duration::from_millis(100));
            loop {
                tokio::select! {
                    biased;
                    _ = gesture.cancelled() => break,
                    _ = desktop.tick() => {}
                }
                if !runner
                    .drops
                    .lock()
                    .unwrap()
                    .active
                    .get(&drop_id)
                    .is_some_and(|entry| !entry.resolved)
                {
                    break;
                }
                if !runner.backend.input_desktop_active() {
                    runner.cancel_unresolved_drop(drop_id);
                    break;
                }
            }
        });
    }

    fn cancel_unresolved_drop(&self, drop_id: u64) {
        let removed = {
            let mut drops = self.drops.lock().unwrap();
            if !drops
                .active
                .get(&drop_id)
                .is_some_and(|entry| !entry.resolved)
            {
                return;
            }
            drops.finish(drop_id)
        };
        if let Some(entry) = removed {
            entry.cancel();
            let _ = self
                .conn
                .send_control_reliable(CollabControl::DragDropEnded {
                    drop_id,
                    accepted: false,
                });
        }
    }

    fn resolve_release(
        conn: &CollabConn,
        drops: &std::sync::Weak<Mutex<CompanionDrops>>,
        drop_id: u64,
    ) -> bool {
        let Some(drops) = drops.upgrade() else {
            return false;
        };
        let mut drops = drops.lock().unwrap();
        let Some(entry) = drops.active.get_mut(&drop_id) else {
            return false;
        };
        if !entry.resolved {
            if !conn.send_control_reliable(CollabControl::DragReleaseResolved { drop_id }) {
                return false;
            }
            entry.resolved = true;
        }
        true
    }

    fn drop_callbacks(&self, drop_id: u64, focus_token: &CancellationToken) -> DropCallbacks {
        let handle = tokio::runtime::Handle::current();
        let save_conn = self.conn.clone();
        let save_drops = Arc::downgrade(&self.drops);
        let save_handle = handle.clone();
        let save_cancel = focus_token.clone();
        let save: SaveDrop = Box::new(move |directory: PathBuf| {
            // Explorer has already latched a destination. Do not wait for
            // path validation, transfer admission, or a Files save receipt.
            if !Self::resolve_release(&save_conn, &save_drops, drop_id) {
                return Err(FILE_DRAG_UNAVAILABLE_ERROR.into());
            }
            let (tx, rx) = oneshot::channel();
            save_handle.spawn(async move {
                let job = async {
                    let directory = tokio::task::spawn_blocking(move || {
                        let raw = directory
                            .to_str()
                            .ok_or("drop target is not valid Unicode")?;
                        validate_drag_save_dir(raw)
                    })
                    .await
                    .map_err(|error| error.to_string())??;
                    let (done, completion) = oneshot::channel();
                    {
                        let drops = save_drops.upgrade().ok_or("file drop cancelled")?;
                        let mut drops = drops.lock().unwrap();
                        let entry = drops
                            .active
                            .get_mut(&drop_id)
                            .ok_or("file drop cancelled")?;
                        entry.destination = Some(directory.clone());
                        entry.completion = Some(done);
                    }
                    let reply = save_conn
                        .call(
                            move |req_id| CollabControl::DragDropSave {
                                req_id,
                                drop_id,
                                directory: directory.to_string_lossy().into_owned(),
                            },
                            DRAG_RPC_TIMEOUT,
                        )
                        .await
                        .map_err(|error| error.to_string())?;
                    match reply {
                        CollabControl::DragDropSaveReply { result, .. } => result?,
                        _ => return Err("unexpected protocol reply to DragDropSave".into()),
                    }
                    tokio::select! {
                        biased;
                        result = completion => result.unwrap_or_else(|_| Err("drop result unconfirmed".into())),
                        _ = save_conn.cancel_token().cancelled() => Err("drop result unconfirmed".into()),
                    }
                };
                let result = tokio::select! {
                    biased;
                    result = job => result,
                    _ = save_cancel.cancelled() => Err("file drop cancelled".to_owned()),
                };
                if let Some(drops) = save_drops.upgrade()
                    && finish_companion_drop(&drops, drop_id)
                    && result.is_err()
                {
                    let _ =
                        save_conn.send_control_reliable(CollabControl::DragDropDiscard { drop_id });
                }
                let _ = tx.send(result);
            });
            Ok(rx)
        });

        #[cfg(windows)]
        let claim = {
            let claim_conn = self.conn.clone();
            let claim_drops = Arc::downgrade(&self.drops);
            let claim_cancel = focus_token.clone();
            Box::new(move || {
                let guard = CancellationToken::new();
                if !Self::resolve_release(&claim_conn, &claim_drops, drop_id) {
                    guard.cancel();
                    return guard.drop_guard();
                }
                let released = guard.clone();
                handle.spawn(async move {
                    let result = claim_conn
                        .call(
                            move |req_id| CollabControl::DragDropClaim { req_id, drop_id },
                            DRAG_RPC_TIMEOUT,
                        )
                        .await;
                    let accepted = matches!(
                        result,
                        Ok(CollabControl::DragDropClaimReply { result: Ok(()), .. })
                    );
                    if accepted {
                        tokio::select! {
                            _ = claim_cancel.cancelled() => return,
                            _ = released.cancelled() => {}
                        }
                    }
                    if let Some(drops) = claim_drops.upgrade()
                        && finish_companion_drop(&drops, drop_id)
                    {
                        let _ = claim_conn.send_control_reliable(CollabControl::DragDropEnded {
                            drop_id,
                            accepted,
                        });
                    }
                });
                guard.drop_guard()
            })
        };

        let discard_conn = self.conn.clone();
        let discard_drops = Arc::downgrade(&self.drops);
        DropCallbacks {
            save,
            #[cfg(windows)]
            claim,
            discard: Box::new(move || {
                if let Some(drops) = discard_drops.upgrade()
                    && finish_companion_drop(&drops, drop_id)
                {
                    let _ = discard_conn
                        .send_control_reliable(CollabControl::DragDropDiscard { drop_id });
                }
            }),
        }
    }

    pub(crate) fn cancel_all(&self) {
        let entries = {
            let mut drops = self.drops.lock().unwrap();
            if drops.closed {
                return;
            }
            drops.closed = true;
            drops.pending_cancels.clear();
            drops.finished.clear();
            std::mem::take(&mut drops.active)
        };
        self.backend.clear_drag_edge();
        self.selection_slots.close();
        self.selections.lock().unwrap().clear();
        for entry in entries.into_values() {
            entry.cancel();
        }
    }
}

/// Consume the declared file/tree from the credit-controlled pipe. The
/// interactive process verifies the body again before publishing the root.
async fn receive_drop_body(
    directory: PathBuf,
    offer: &FileOffer,
    reader: IncomingCollabStream,
    reply: &OutgoingCollabStream,
    cancel: &CancellationToken,
) -> Result<(), String> {
    let directory = tokio::task::spawn_blocking(move || {
        let raw = directory
            .to_str()
            .ok_or("drop target is not valid Unicode")?;
        validate_drag_save_dir(raw)
    })
    .await
    .map_err(|error| error.to_string())??;
    if cancel.is_cancelled() {
        return Err("file drop cancelled".into());
    }
    let mut sink = open_drag_destination(&directory, offer)
        .await
        .map_err(|error| error.to_string())?;
    let transfer = async {
        reply
            .send_chunk(0, &[])
            .await
            .map_err(|error| error.to_string())?;
        verify_drop_body(offer, reader, sink.as_mut()).await
    };
    let received = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err("file drop cancelled".into()),
        result = transfer => result,
    };
    if let Err(error) = received {
        // Join any Tokio file write before removing an owned partial on Windows.
        sink.discard()
            .await
            .map_err(|cleanup| format!("{error}: {cleanup}"))?;
        return Err(error);
    }
    if let Err(error) = sink.save().await {
        sink.discard()
            .await
            .map_err(|cleanup| format!("{error}: {cleanup}"))?;
        return Err(error.to_string());
    }
    let saved = sink
        .local_path()
        .and_then(|path| path.to_str())
        .ok_or("companion did not return a Unicode saved path")?;
    reply
        .send_chunk(1, saved.as_bytes())
        .await
        .map_err(|error| error.to_string())
}

async fn verify_drop_body(
    offer: &FileOffer,
    mut reader: IncomingCollabStream,
    sink: &mut (dyn FileSink + Send),
) -> Result<(), String> {
    let mut received = 0u64;
    let mut next_entry = 1u64;
    let mut current = None::<TreeEntry>;
    let mut offset = 0u64;
    let mut body_hash = Sha256::new();
    let mut tree_hash = Sha256::new();
    let invalid = || FileError::InvalidFile.to_string();
    while let Some((position, body)) = reader
        .next_owned_chunk()
        .await
        .map_err(|error| error.to_string())?
    {
        if position == DROP_RECORD {
            let count = offer.tree_entries.ok_or_else(invalid)?;
            match serde_json::from_slice::<DropRecord>(body.payload()).map_err(|_| invalid())? {
                DropRecord::Entry { entry } => {
                    if current.is_some()
                        || entry.id != next_entry
                        || entry.id > count
                        || entry.parent >= entry.id
                        || !file_transfer::is_basename(&entry.name)
                    {
                        return Err(invalid());
                    }
                    if let TreeKind::File { size, sha256 } = &entry.kind {
                        if *size > offer.size - received
                            || !file_transfer::is_lowercase_hex(sha256, 64)
                        {
                            return Err(invalid());
                        }
                    }
                    sink.begin_entry(&entry)
                        .map_err(|error| error.to_string())?;
                    file_transfer::update_tree_digest(&mut tree_hash, &entry);
                    current = Some(entry);
                    offset = 0;
                    body_hash = Sha256::new();
                }
                DropRecord::FinishEntry => {
                    let entry = current.take().ok_or_else(invalid)?;
                    let valid = match entry.kind {
                        TreeKind::Directory => offset == 0,
                        TreeKind::File { size, sha256 } => {
                            offset == size && hex::encode(body_hash.clone().finalize()) == sha256
                        }
                    };
                    if !valid {
                        return Err(FileError::IntegrityMismatch.to_string());
                    }
                    sink.finish_entry()
                        .await
                        .map_err(|error| error.to_string())?;
                    next_entry += 1;
                }
            }
        } else {
            let length = body.payload().len() as u64;
            let limit = match current.as_ref().map(|entry| &entry.kind) {
                Some(TreeKind::File { size, .. }) => *size,
                None if offer.tree_entries.is_none() => offer.size,
                _ => return Err(invalid()),
            };
            if length == 0
                || position != offset
                || length > limit - offset
                || length > offer.size - received
            {
                return Err(invalid());
            }
            body_hash.update(body.payload());
            sink.write(offset, body.payload().to_vec())
                .await
                .map_err(|error| error.to_string())?;
            offset += length;
            received += length;
        }
    }
    let verified = match offer.tree_entries {
        Some(entries) => {
            current.is_none()
                && next_entry == entries + 1
                && hex::encode(tree_hash.finalize()) == offer.sha256
        }
        None => hex::encode(body_hash.finalize()) == offer.sha256,
    };
    if received != offer.size || !verified {
        return Err(FileError::IntegrityMismatch.to_string());
    }
    if offer.tree_entries.is_some() {
        sink.verify_tree()
            .await
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

impl Drop for CompanionDragRunner {
    fn drop(&mut self) {
        self.cancel_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        native_file_transfer::DragFile,
        windows_service::{
            collab_bridge::CollabClient,
            ipc::{
                ControlMessage, FrameReader, IPC_VERSION, IpcFrame, PipeRole, ValidatedPipeClient,
                write_control_with_timeout,
            },
        },
    };
    use tokio::sync::{Notify, mpsc};

    fn sample_drag_selection() -> DragSelection {
        DragSelection {
            items: vec![DragFile {
                id: "item-1".into(),
                name: "a.txt".into(),
                size: 12,
                tree_entries: None,
                preview: None,
            }],
        }
    }

    async fn connect_test_collab(
        hub: &Arc<CollabHub>,
        cancel: CancellationToken,
    ) -> (
        CollabClient,
        mpsc::Receiver<CollabControl>,
        tokio::task::JoinHandle<()>,
    ) {
        let (mut server_io, client_io) = tokio::io::duplex(64 * 1024);
        let hub_clone = hub.clone();
        let server_cancel = cancel.clone();
        let server_task = tokio::spawn(async move {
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
                other => panic!("expected UserCollab Hello, got {other:?}"),
            };
            write_control_with_timeout(
                &mut server_io,
                &ControlMessage::Welcome {
                    service_name: "MioCubeDragTest".into(),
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
            1001,
            1,
            vec![CAP_FILE_DRAG_V1.to_owned()],
            cancel.child_token(),
        )
        .await
        .expect("connect collab");
        assert!(
            client
                .conn()
                .capabilities()
                .iter()
                .any(|c| c == CAP_FILE_DRAG_V1),
            "register a drag handler before connecting the companion"
        );
        client.conn().publish_drag_ready(true).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !hub.drag_ready() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        (client, inbox, server_task)
    }

    #[tokio::test]
    async fn companion_streams_pinned_sources_and_verified_drops_over_duplex_conn_three() {
        struct TestIncoming;
        impl IncomingDrag for TestIncoming {
            fn activate(&mut self) -> Result<(), ClientError> {
                Ok(())
            }
            fn release(&self, _point: Point, _focus: &FocusStop) {}
            fn release_pending(&self) -> bool {
                false
            }
        }
        struct TestBackend(Mutex<Option<oneshot::Sender<DropCallbacks>>>);
        impl CompanionDragBackend for TestBackend {
            fn arm_drag_edge(&self, _cursor: Point, _delta: Point) {}
            fn clear_drag_edge(&self) {}
            fn prepare_drop(
                &self,
                _selection: DragSelection,
                _focus: CancellationToken,
                callbacks: DropCallbacks,
            ) -> PrepareDrop {
                let _ = self.0.lock().unwrap().take().unwrap().send(callbacks);
                Box::pin(async { Ok(Box::new(TestIncoming) as Box<dyn IncomingDrag>) })
            }
        }

        let hub = Arc::new(CollabHub::new());
        let host = CompanionDesktopDragHost::new_fail_closed(hub.clone());
        let capture = Arc::new(CaptureQueue::default());
        host.set_outgoing_capture(capture.clone());
        hub.register_handler(host.clone());
        let cancel = CancellationToken::new();
        let (client, mut inbox, server) = connect_test_collab(&hub, cancel.clone()).await;
        let (callbacks, prepared) = oneshot::channel();
        let runner = CompanionDragRunner::new(
            client.conn().clone(),
            Arc::new(TestBackend(Mutex::new(Some(callbacks)))),
        );
        let dispatch = tokio::spawn({
            let runner = runner.clone();
            async move {
                while let Some(control) = inbox.recv().await {
                    runner.handle_control(control).await;
                }
            }
        });
        // Ten seconds of real work plus the simulated transfer interval.
        tokio::time::timeout(Duration::from_secs(1811), async {
            let workspace = tempfile::tempdir().unwrap();
            let input = workspace.path().join("companion-source.bin");
            let destination = workspace.path().join("interactive-destination");
            let folder = workspace.path().join("pinned-folder");
            std::fs::create_dir(&folder).unwrap();
            std::fs::create_dir(folder.join("empty")).unwrap();
            std::fs::write(folder.join("child.txt"), b"directory body").unwrap();
            let data: Vec<u8> = (0..COLLAB_CHUNK_MAX_PAYLOAD * 9 + 3)
                .map(|index| (index % 241) as u8)
                .collect();
            std::fs::write(&input, &data).unwrap();
            std::fs::create_dir(&destination).unwrap();

            let live = CancellationToken::new();
            let slots = runner
                .selection_slots
                .clone()
                .try_acquire_many_owned(MAX_ACTIVE_DRAG_SESSIONS as u32)
                .unwrap();
            let rejected = runner
                .emit_stream_selection(
                    Point::default(),
                    Point::new(1, 0),
                    vec![workspace.path().join("missing")],
                    live.clone(),
                )
                .await
                .unwrap_err();
            assert!(matches!(
                rejected.downcast_ref::<FileError>(),
                Some(FileError::Busy)
            ));
            drop(slots);
            let id = runner
                .emit_stream_selection(
                    Point::new(1, 2),
                    Point::new(1, 0),
                    vec![input.clone(), folder.clone()],
                    live.clone(),
                )
                .await
                .unwrap();
            let Capture::FileDrag {
                source: FileDragSource::Companion(selection),
                live: remote_live,
                ..
            } = capture.recv().await
            else {
                panic!("Conn #3 must forward descriptors, not paths");
            };
            let item = &selection.descriptor.items[0];
            assert_eq!(item.name, "companion-source.bin");
            assert_eq!(item.size, data.len() as u64);
            // The old filename must not be reopened, even for an offset read.
            std::fs::rename(&input, workspace.path().join("renamed.bin")).unwrap();
            std::fs::write(input, b"wrong source").unwrap();
            let mut reader = selection.source.open(0, None, item.size);
            live.cancel();
            remote_live.cancelled().await;
            let position = (COLLAB_CHUNK_MAX_PAYLOAD + 7) as u64;
            let original = reader
                .read_at(position, COLLAB_CHUNK_MAX_PAYLOAD)
                .await
                .unwrap();
            assert_eq!(
                original,
                data[position as usize..position as usize + COLLAB_CHUNK_MAX_PAYLOAD]
            );
            let split = position + COLLAB_CHUNK_MAX_PAYLOAD as u64;
            let start = split as usize;
            assert_eq!(
                reader.read_at(split, 7).await.unwrap(),
                data[start..start + 7]
            );
            assert_eq!(
                reader
                    .read_at(split + 7, COLLAB_CHUNK_MAX_PAYLOAD)
                    .await
                    .unwrap(),
                data[start + 7..start + 7 + COLLAB_CHUNK_MAX_PAYLOAD]
            );

            let offer = FileOffer {
                selected_destination: true,
                tree_entries: None,
                id: item.id.clone(),
                name: item.name.clone(),
                size: item.size,
                sha256: hex::encode(Sha256::digest(&data)),
            };
            let folder_item = &selection.descriptor.items[1];
            let count = folder_item.tree_entries.unwrap();
            let manifest = selection.source.manifest(1, count).await.unwrap();
            let mut tree_hash = Sha256::new();
            let mut tree_entries = Vec::new();
            for (index, entry) in manifest.into_iter().enumerate() {
                let id = (index + 1) as u64;
                let (kind, bytes) = if let Some(size) = entry.size {
                    let mut reader = selection.source.open(1, Some(id), size);
                    let bytes = reader.read_at(0, size as usize).await.unwrap();
                    assert_eq!(bytes, b"directory body");
                    (
                        TreeKind::File {
                            size,
                            sha256: hex::encode(Sha256::digest(&bytes)),
                        },
                        Some(bytes),
                    )
                } else {
                    assert_eq!(entry.name, "empty");
                    (TreeKind::Directory, None)
                };
                let entry = TreeEntry {
                    id,
                    parent: entry.parent as u64,
                    name: entry.name,
                    kind,
                };
                file_transfer::update_tree_digest(&mut tree_hash, &entry);
                tree_entries.push((entry, bytes));
            }
            let folder_offer = FileOffer {
                selected_destination: true,
                tree_entries: Some(count),
                id: folder_item.id.clone(),
                name: folder_item.name.clone(),
                size: folder_item.size,
                sha256: hex::encode(tree_hash.finalize()),
            };
            let compare = data.clone();
            let sent = Arc::new(AtomicBool::new(false));
            let dispatch_sent = sent.clone();
            let mut drag = host
                .prepare_streamed_drop(
                    selection.descriptor.clone(),
                    CancellationToken::new(),
                    DropCallbacks {
                        #[cfg(windows)]
                        claim: Box::new(|| CancellationToken::new().drop_guard()),
                        save: Box::new(|_| {
                            panic!("Session 0 must not receive a local save callback")
                        }),
                        discard: Box::new(|| {}),
                    },
                    Box::new(move |storage| {
                        let (tx, rx) = oneshot::channel();
                        tokio::spawn(async move {
                            let outcome = async {
                                let mut forged = offer.clone();
                                forged.name = "not-in-the-drop.bin".into();
                                assert!(storage.open_receive(&forged).await.is_err());
                                let mut sink = storage.open_receive(&offer).await?;
                                let mut offset = 0;
                                for chunk in compare.chunks(COLLAB_CHUNK_MAX_PAYLOAD) {
                                    sink.write(offset, chunk.to_vec()).await?;
                                    offset += chunk.len() as u64;
                                    if offset < offer.size {
                                        // Nine gaps, all with real progress, span 1,801 s.
                                        let seconds = if offset == chunk.len() as u64 {
                                            201
                                        } else {
                                            200
                                        };
                                        tokio::time::pause();
                                        tokio::time::advance(Duration::from_secs(seconds)).await;
                                        tokio::time::resume();
                                    }
                                }
                                let name = sink.save().await?;
                                assert_eq!(name, offer.name);
                                let mut tree = storage.open_receive(&folder_offer).await?;
                                for (entry, bytes) in tree_entries {
                                    tree.begin_entry(&entry)?;
                                    if let Some(bytes) = bytes {
                                        tree.write(0, bytes).await?;
                                    }
                                    tree.finish_entry().await?;
                                }
                                assert_eq!(tree.save().await?, folder_offer.name);
                                dispatch_sent.store(true, Ordering::Release);
                                Ok::<_, FileError>(())
                            }
                            .await;
                            let _ = tx.send(outcome.map_err(|error| error.to_string()));
                        });
                        Ok(rx)
                    }),
                )
                .await
                .unwrap();
            drag.activate().unwrap();
            let callbacks = prepared.await.unwrap();
            assert!(!destination.join(&item.name).exists());
            (callbacks.save)(destination.clone())
                .unwrap()
                .await
                .unwrap()
                .unwrap();
            assert!(sent.load(Ordering::Acquire));
            assert_eq!(std::fs::read(destination.join(&item.name)).unwrap(), data);
            assert!(!destination.join("not-in-the-drop.bin").exists());
            let saved_folder = destination.join(&folder_item.name);
            assert!(saved_folder.join("empty").is_dir());
            assert_eq!(
                std::fs::read(saved_folder.join("child.txt")).unwrap(),
                b"directory body"
            );
            drop(reader);
            drop(selection);
            // The release message must close the pinned companion handle.
            while runner.selections.lock().unwrap().contains_key(&id) {
                tokio::task::yield_now().await;
            }
            assert_eq!(
                runner.selection_slots.available_permits(),
                MAX_ACTIVE_DRAG_SESSIONS
            );
        })
        .await
        .unwrap();
        cancel.cancel();
        server.await.unwrap();
        dispatch.await.unwrap();
    }

    #[test]
    fn drag_path_validator_blocks_confused_deputy_paths() {
        assert!(validate_drag_local_path("").is_err());
        assert!(validate_drag_local_path("relative/file.txt").is_err());
        assert!(validate_drag_local_path(r"C:\Users\alice\..\Windows\win.ini").is_err());
        assert!(validate_drag_local_path("/home/alice/../etc/passwd").is_err());
        assert!(validate_drag_local_path(r"\\attacker\share\payload.exe").is_err());
        assert!(validate_drag_local_path(r"\\?\C:\Users\alice\doc.txt").is_err());
        assert!(validate_drag_local_path(r"\\.\PhysicalDrive0").is_err());
        assert!(validate_drag_local_path(r"C:\Users\alice\doc.txt:evil_ads").is_err());
        assert!(validate_drag_local_path(r"C:\Windows\System32\cmd.exe").is_err());
        assert!(validate_drag_local_path(r"C:\ProgramData\MioCube\node.key").is_err());
        assert!(validate_drag_local_path("/etc/shadow").is_err());
        assert!(validate_drag_local_path("/home/alice/bad\0name").is_err());

        assert!(validate_drag_path_syntax(r"C:\Users\alice\Desktop\report.pdf").is_ok());
        assert!(validate_drag_path_syntax(r"C:\Users\alice\Desktop\Dropped").is_ok());
        assert!(validate_drag_path_syntax(r"C:\Users\alice\.. \Windows\win.ini").is_err());
        let tmp_dir = std::env::temp_dir().join("miocube-drag-validate-test");
        assert!(validate_drag_save_dir(&tmp_dir.to_string_lossy()).is_ok());
    }

    #[test]
    fn companion_checks_source_and_save_target_types() {
        let parent = tempfile::tempdir().unwrap();
        let file = parent.path().join("source.txt");
        std::fs::write(&file, b"drag payload").unwrap();
        assert_eq!(
            validate_drag_local_path(file.to_str().unwrap()).unwrap(),
            file
        );
        assert!(validate_drag_save_dir(file.to_str().unwrap()).is_err());
        assert!(validate_drag_save_dir(parent.path().to_str().unwrap()).is_ok());
        assert!(validate_drag_local_path(parent.path().join("missing").to_str().unwrap()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn companion_rejects_symlink_ancestors_of_existing_and_new_targets() {
        let parent = tempfile::tempdir().unwrap();
        let actual = parent.path().join("actual");
        std::fs::create_dir(&actual).unwrap();
        std::fs::write(actual.join("source.txt"), b"drag payload").unwrap();
        let alias = parent.path().join("alias");
        std::os::unix::fs::symlink(&actual, &alias).unwrap();
        assert!(validate_drag_local_path(alias.join("source.txt").to_str().unwrap()).is_err());
        assert!(validate_drag_save_dir(alias.join("new").to_str().unwrap()).is_err());
    }

    #[test]
    fn pending_cancel_overflow_cannot_evict_a_tombstone() {
        let mut drops = CompanionDrops::default();
        let limit = COLLAB_MAX_INFLIGHT_RPCS as u64;
        for id in 1..=limit {
            assert!(matches!(drops.cancel(id), Ok(None)));
        }
        assert!(matches!(drops.cancel(1), Ok(None)));
        assert!(drops.cancel(limit + 1).is_err());
        assert_eq!(drops.pending_cancels.len(), COLLAB_MAX_INFLIGHT_RPCS);
        assert!(drops.pending_cancels.contains(&1));
    }

    #[tokio::test]
    async fn fail_closed_service_drag_host_refuses_in_process_file_io() {
        let hub = Arc::new(CollabHub::new());
        let host = CompanionDesktopDragHost::new_fail_closed(hub.clone());
        let capture = Arc::new(CaptureQueue::default());
        host.set_outgoing_capture(capture.clone());
        hub.register_handler(host.clone());

        let cancel = CancellationToken::new();
        let (client, mut inbox, server) = connect_test_collab(&hub, cancel.clone()).await;

        let tmp = tempfile::tempdir().unwrap();
        let existing_file = tmp.path().join("private.dat");
        std::fs::write(&existing_file, b"secret").unwrap();
        let existing_file_str = existing_file.to_string_lossy().into_owned();
        // Prove that calling `validate_drag_save_dir` on this existing regular file WOULD
        // expose a filesystem metadata oracle if it ran before the fail-closed check.
        assert!(
            validate_drag_save_dir(&existing_file_str)
                .unwrap_err()
                .contains("not a directory")
        );

        // 1. Outgoing DragEdgeEntered must fail closed before path validation / capture.
        client
            .conn()
            .send_control(CollabControl::DragEdgeEntered {
                drag_selection_id: 1,
                cursor: Point::new(10, 10),
                delta: Point::new(1, 0),
                paths: vec![existing_file_str.clone()],
            })
            .await
            .expect("send edge entered");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), capture.recv())
                .await
                .is_err(),
            "fail-closed Session 0 host must not accept LocalPaths drag"
        );
        assert!(
            host.state.lock().unwrap().outgoing_drags.is_empty(),
            "fail-closed Session 0 host must not record outgoing drags"
        );

        // 2. Incoming DragDropSave pointing at an existing regular file must fail closed
        //    with SERVICE_DRAG_FILE_IO_UNAVAILABLE rather than running `symlink_metadata`.
        let save_invoked = Arc::new(AtomicBool::new(false));
        let save_invoked_cb = save_invoked.clone();
        let discard_invoked = Arc::new(AtomicBool::new(false));
        let discard_invoked_cb = discard_invoked.clone();
        let reply_task = tokio::spawn(async move {
            while let Some(msg) = inbox.recv().await {
                if let CollabControl::DragPrepareDrop { req_id, .. } = msg {
                    return req_id;
                }
            }
            0
        });
        let prep_host = host.clone();
        let prep_fut = tokio::spawn(async move {
            prep_host
                .prepare_drop(
                    sample_drag_selection(),
                    CancellationToken::new(),
                    DropCallbacks {
                        #[cfg(windows)]
                        claim: Box::new(|| CancellationToken::new().drop_guard()),
                        save: Box::new(move |_| {
                            save_invoked_cb.store(true, Ordering::Release);
                            let (tx, rx) = oneshot::channel();
                            let _ = tx.send(Ok(()));
                            Ok(rx)
                        }),
                        discard: Box::new(move || {
                            discard_invoked_cb.store(true, Ordering::Release);
                        }),
                    },
                )
                .await
        });
        let req_id = tokio::time::timeout(Duration::from_secs(2), reply_task)
            .await
            .unwrap()
            .unwrap();
        client
            .conn()
            .send_control(CollabControl::DragPrepareDropReply {
                req_id,
                result: Ok(()),
            })
            .await
            .unwrap();
        let _incoming = tokio::time::timeout(Duration::from_secs(2), prep_fut)
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        let reply = client
            .conn()
            .call(
                |save_req_id| CollabControl::DragDropSave {
                    req_id: save_req_id,
                    drop_id: 1,
                    directory: existing_file_str.clone(),
                },
                Duration::from_secs(2),
            )
            .await
            .expect("DragDropSaveReply received");
        match reply {
            CollabControl::DragDropSaveReply {
                result: Err(err), ..
            } => assert_eq!(
                err, SERVICE_DRAG_FILE_IO_UNAVAILABLE,
                "fail-closed Session 0 host must not leak filesystem metadata errors"
            ),
            other => panic!("expected fail-closed Err reply, got {other:?}"),
        }
        assert!(
            !save_invoked.load(Ordering::Acquire),
            "fail-closed Session 0 host must never invoke in-process save_fn"
        );
        assert!(
            discard_invoked.load(Ordering::Acquire),
            "fail-closed rejection for the attached bridge's own drop should discard it"
        );

        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
    }

    #[tokio::test]
    async fn detached_bridge_cannot_probe_paths_or_abort_newer_bridge_active_drop() {
        struct StaleBridgeForwarder {
            host: Arc<CompanionDesktopDragHost>,
            spoofed_bridge_id: u64,
            ended: Arc<Notify>,
        }

        impl CollabSubsystemHandler for StaleBridgeForwarder {
            fn capabilities(&self) -> &'static [&'static str] {
                &[CAP_FILE_DRAG_V1]
            }

            fn on_attach(&self, _attachment: &CollabAttachment) {}

            fn on_detach(&self, _bridge_id: u64, _reason: &str) {}

            fn handle_message(
                self: Arc<Self>,
                _bridge_id: u64,
                conn: &Arc<CollabConn>,
                message: &CollabControl,
            ) -> bool {
                let handled =
                    self.host
                        .clone()
                        .handle_message(self.spoofed_bridge_id, conn, message);
                if matches!(message, CollabControl::DragDropEnded { .. }) {
                    self.ended.notify_one();
                }
                handled
            }
        }

        let hub = Arc::new(CollabHub::new());
        // Use test-enabled `new` (allow_in_process_file_io = true) so we verify that
        // detached-bridge isolation holds even when in-process file I/O is enabled.
        let host = CompanionDesktopDragHost::new(hub.clone());
        let capture = Arc::new(CaptureQueue::default());
        host.set_outgoing_capture(capture.clone());
        hub.register_handler(host.clone());

        let cancel = CancellationToken::new();
        let (active_client, mut active_inbox, active_server) =
            connect_test_collab(&hub, cancel.clone()).await;
        let active_bridge_id = hub.active().expect("active bridge").bridge_id;

        let stale_hub = Arc::new(CollabHub::new());
        let stale_ended = Arc::new(Notify::new());
        stale_hub.register_handler(Arc::new(StaleBridgeForwarder {
            host: host.clone(),
            spoofed_bridge_id: active_bridge_id + 1,
            ended: stale_ended.clone(),
        }));
        let (stale_client, _stale_inbox, stale_server) =
            connect_test_collab(&stale_hub, cancel.clone()).await;

        let tmp = tempfile::tempdir().unwrap();
        let existing_file = tmp.path().join("private.dat");
        std::fs::write(&existing_file, b"secret").unwrap();
        let existing_file_str = existing_file.to_string_lossy().into_owned();
        let valid_dir = tmp.path().join("drop_target");
        std::fs::create_dir_all(&valid_dir).unwrap();
        let valid_dir_str = valid_dir.to_string_lossy().into_owned();
        assert!(
            validate_drag_save_dir(&existing_file_str)
                .unwrap_err()
                .contains("not a directory")
        );

        // Prepare drop_id = 1 owned by the currently attached bridge.
        let save_invoked = Arc::new(AtomicBool::new(false));
        let save_invoked_cb = save_invoked.clone();
        let discard_invoked = Arc::new(AtomicBool::new(false));
        let discard_invoked_cb = discard_invoked.clone();
        let prep_host = host.clone();
        let prep_fut = tokio::spawn(async move {
            prep_host
                .prepare_drop(
                    sample_drag_selection(),
                    CancellationToken::new(),
                    DropCallbacks {
                        #[cfg(windows)]
                        claim: Box::new(|| CancellationToken::new().drop_guard()),
                        save: Box::new(move |_| {
                            save_invoked_cb.store(true, Ordering::Release);
                            let (tx, rx) = oneshot::channel();
                            let _ = tx.send(Ok(()));
                            Ok(rx)
                        }),
                        discard: Box::new(move || {
                            discard_invoked_cb.store(true, Ordering::Release);
                        }),
                    },
                )
                .await
        });
        // Keep the inbox alive for SaveFinished, separate from the admission RPC.
        let Some(CollabControl::DragPrepareDrop {
            req_id, drop_id: 1, ..
        }) = tokio::time::timeout(Duration::from_secs(2), active_inbox.recv())
            .await
            .unwrap()
        else {
            panic!("expected DragPrepareDrop for the active drop");
        };
        active_client
            .conn()
            .send_control(CollabControl::DragPrepareDropReply {
                req_id,
                result: Ok(()),
            })
            .await
            .unwrap();
        let _incoming = tokio::time::timeout(Duration::from_secs(2), prep_fut)
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        // 1. Detached bridge sending DragEdgeEntered must not forward or mutate state.
        stale_client
            .conn()
            .send_control(CollabControl::DragEdgeEntered {
                drag_selection_id: 9,
                cursor: Point::new(10, 10),
                delta: Point::new(1, 0),
                paths: vec![existing_file_str.clone()],
            })
            .await
            .expect("send stale edge entered");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), capture.recv())
                .await
                .is_err(),
            "detached bridge must not push DragEdgeEntered to capture"
        );
        assert!(host.state.lock().unwrap().outgoing_drags.is_empty());

        // 2. Detached bridge sending DragDropSave with an existing file must get
        //    FILE_DRAG_UNAVAILABLE_ERROR (no metadata oracle) and MUST NOT abort drop_id = 1.
        let stale_reply = stale_client
            .conn()
            .call(
                |save_req_id| CollabControl::DragDropSave {
                    req_id: save_req_id,
                    drop_id: 1,
                    directory: existing_file_str.clone(),
                },
                Duration::from_secs(2),
            )
            .await
            .expect("stale DragDropSaveReply received");
        match stale_reply {
            CollabControl::DragDropSaveReply {
                result: Err(err), ..
            } => assert_eq!(
                err, FILE_DRAG_UNAVAILABLE_ERROR,
                "detached bridge must fail closed before path validation"
            ),
            other => panic!("expected detached Err reply, got {other:?}"),
        }
        assert!(
            !discard_invoked.load(Ordering::Acquire),
            "detached bridge DragDropSave must not discard newer bridge's active drop"
        );
        assert!(
            host.state.lock().unwrap().active_drops.contains_key(&1),
            "newer bridge's active drop must remain intact after detached DragDropSave"
        );

        // 3. Detached bridge sending DragDropDiscard / DragDropEnded must also be ignored.
        stale_client
            .conn()
            .send_control(CollabControl::DragDropDiscard { drop_id: 1 })
            .await
            .unwrap();
        stale_client
            .conn()
            .send_control(CollabControl::DragDropEnded {
                drop_id: 1,
                accepted: false,
            })
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), stale_ended.notified())
            .await
            .expect("stale DragDropEnded was not dispatched");
        assert!(!discard_invoked.load(Ordering::Acquire));
        assert!(host.state.lock().unwrap().active_drops.contains_key(&1));

        // 4. Active bridge can still complete DragDropSave normally on drop_id = 1.
        let active_reply = active_client
            .conn()
            .call(
                |save_req_id| CollabControl::DragDropSave {
                    req_id: save_req_id,
                    drop_id: 1,
                    directory: valid_dir_str,
                },
                Duration::from_secs(2),
            )
            .await
            .expect("active DragDropSaveReply received");
        match active_reply {
            CollabControl::DragDropSaveReply { result: Ok(()), .. } => {}
            other => panic!("expected active Ok(()) reply, got {other:?}"),
        }
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), active_inbox.recv())
                .await
                .expect("active save did not finish"),
            Some(
                DragStreamControl::SaveFinished {
                    drop_id: 1,
                    result: Ok(())
                }
                .encode()
            )
        );
        assert!(active_client.conn().is_open());
        assert!(!host.state.lock().unwrap().active_drops.contains_key(&1));
        assert!(save_invoked.load(Ordering::Acquire));
        assert!(!discard_invoked.load(Ordering::Acquire));

        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), active_server).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), stale_server).await;
    }

    #[tokio::test]
    async fn companion_drag_runner_cleans_up_drops_on_prepare_cancel_and_discard() {
        struct GateBackend {
            entered: Arc<Notify>,
            gate: Arc<Notify>,
        }
        struct DummyIncoming;
        impl IncomingDrag for DummyIncoming {
            fn activate(&mut self) -> Result<(), ClientError> {
                Ok(())
            }
            fn release(&self, _point: Point, _focus: &FocusStop) {}
            fn release_pending(&self) -> bool {
                false
            }
        }
        impl CompanionDragBackend for GateBackend {
            fn arm_drag_edge(&self, _cursor: Point, _delta: Point) {}
            fn clear_drag_edge(&self) {}
            fn prepare_drop(
                &self,
                _selection: DragSelection,
                _focus: CancellationToken,
                _callbacks: DropCallbacks,
            ) -> PrepareDrop {
                let entered = self.entered.clone();
                let gate = self.gate.clone();
                Box::pin(async move {
                    entered.notify_one();
                    gate.notified().await;
                    Ok(Box::new(DummyIncoming) as Box<dyn IncomingDrag>)
                })
            }
        }

        let hub = Arc::new(CollabHub::new());
        hub.register_handler(CompanionDesktopDragHost::new_fail_closed(hub.clone()));
        let cancel = CancellationToken::new();
        let (client, _inbox, server) = connect_test_collab(&hub, cancel.clone()).await;

        let entered = Arc::new(Notify::new());
        let gate = Arc::new(Notify::new());
        let backend = Arc::new(GateBackend {
            entered: entered.clone(),
            gate: gate.clone(),
        });
        let runner = CompanionDragRunner::new(client.conn().clone(), backend);

        assert!(
            runner
                .handle_control(CollabControl::DragCancelDrop { drop_id: 54 })
                .await
        );
        assert!(
            runner
                .handle_control(CollabControl::DragPrepareDrop {
                    req_id: 2,
                    drop_id: 54,
                    selection: CollabDragSelection::from(&sample_drag_selection()),
                })
                .await
        );
        assert_eq!(runner.active_drop_count(), 0);
        assert!(runner.drops.lock().unwrap().finished.contains(&54));

        // Start prepare_drop for drop_id=55, wait until backend is inside prepare_drop,
        // then send DragCancelDrop BEFORE prepare_drop finishes!
        let prep_msg = CollabControl::DragPrepareDrop {
            req_id: 1,
            drop_id: 55,
            selection: CollabDragSelection::from(&sample_drag_selection()),
        };
        assert!(runner.handle_control(prep_msg).await);
        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .expect("entered prepare_drop");
        assert_eq!(runner.active_drop_count(), 1);

        // Cancel during preparation must remove the Preparing entry immediately.
        assert!(
            runner
                .handle_control(CollabControl::DragCancelDrop { drop_id: 55 })
                .await
        );
        assert_eq!(runner.active_drop_count(), 0);

        // Release gate: resolved IncomingDrag must NOT be re-inserted!
        gate.notify_one();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            runner.active_drop_count(),
            0,
            "cancelled prepare_drop must not leak into CompanionDragRunner.drops"
        );

        // A terminal OLE discard and a validation failure both remove their entries.
        let token = CancellationToken::new();
        for id in [56, 57] {
            runner
                .drops
                .lock()
                .unwrap()
                .begin(
                    id,
                    CompanionDropEntry {
                        focus: FocusStop::new_for_agent(),
                        token: token.child_token(),
                        incoming: Some(Arc::new(Mutex::new(Box::new(DummyIncoming)))),
                        selection: sample_drag_selection(),
                        resolved: false,
                        destination: None,
                        completion: None,
                        opened: HashSet::new(),
                    },
                )
                .unwrap();
        }
        (runner.drop_callbacks(56, &token).discard)();
        assert_eq!(runner.active_drop_count(), 1);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("not-a-directory");
        std::fs::write(&file, b"private").unwrap();
        let callback = runner.drop_callbacks(57, &token);
        let outcome = tokio::time::timeout(Duration::from_secs(2), (callback.save)(file).unwrap())
            .await
            .unwrap()
            .unwrap();
        assert!(outcome.unwrap_err().contains("not a directory"));
        assert_eq!(runner.active_drop_count(), 0);

        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
    }
}

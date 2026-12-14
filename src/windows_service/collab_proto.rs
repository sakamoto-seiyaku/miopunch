//! Wire protocol for Conn #3 (`PipeRole::UserCollab`) between the Session 0
//! Host Service and the active console Session N User Companion.
//!
//! All control messages travel inside `ControlMessage::CollabMessage`, while
//! bulk payloads (`> 64 KiB` clipboard representations and virtual clipboard
//! file streams) travel over bounded-credit
//! `BinaryChannelKind::ClipboardChunk` (6) and `BinaryChannelKind::FileChunk` (5)
//! frames prefixed with a 17-byte header:
//! `subkind: u8 | stream_id: u64 LE | offset_or_seq: u64 LE`.
//! Conn #4 file transfer uses the same chunk header on its own connection.

use serde::{Deserialize, Serialize};

use crate::{
    clipboard::{ClipboardError, FileSelectionManifest, Format},
    desktop_input::Point,
    native_file_transfer::{DragEntry, DragFile, DragSelection},
};

use super::ipc::IpcError;

/// Fixed binary chunk header length: `subkind: u8` + `stream_id: u64 LE` + `offset_or_seq: u64 LE`.
pub const COLLAB_CHUNK_HEADER_LEN: usize = 17;
/// Maximum payload bytes per bulk chunk frame (256 KiB).
pub const COLLAB_CHUNK_MAX_PAYLOAD: usize = 256 * 1024;
/// Maximum per-stream in-flight credit window in chunks (8 × 256 KiB = 2 MiB).
pub const COLLAB_WINDOW_CHUNKS: u32 = 8;
/// Replenish credits once this many chunks have been consumed (4 × 256 KiB = 1 MiB).
pub const COLLAB_REPLENISH_THRESHOLD: u32 = 4;
/// Maximum concurrent in-flight RPC requests per direction on Conn #3.
pub const COLLAB_MAX_INFLIGHT_RPCS: usize = 64;
/// Bounded outbound IPC frame queue capacity.
pub const COLLAB_OUTBOUND_QUEUE_CAP: usize = 128;
/// Bounded reliable control inbox capacity.
pub const COLLAB_INBOX_QUEUE_CAP: usize = 256;
/// Maximum clipboard representation sent inline in JSON control messages (64 KiB).
pub const COLLAB_INLINE_CLIPBOARD_LIMIT: usize = 64 * 1024;
/// Capability tag for clipboard bridging on Conn #3.
pub const CAP_CLIPBOARD_V1: &str = "clipboard_v1";
/// Capability tag for cross-screen file drag bridging on Conn #3.
pub const CAP_FILE_DRAG_V1: &str = "file_drag_v1";
/// Capability tag reserved for T5-B file transfer storage bridging.
pub const CAP_FILE_TRANSFER_V1: &str = "file_transfer_v1";

pub const CAP_NOTIFICATIONS_V1: &str = "notifications_v1";
pub(crate) const NOTIFICATION_QUEUE_CAP: usize = 64;
pub(crate) const NOTIFICATION_FRAME_LIMIT: usize = 16 * 1024;

use miocube_types::{
    NodeId,
    notifications::{
        NotificationCapabilityState, NotificationCounter, NotificationFeedItemDto,
        NotificationHostCommand, NotificationHostEvent, NotificationId,
    },
};

/// Private Conn #3 payload. The outer string lets the mux reject oversized or
/// malformed notification data without decoding it as clipboard control.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct NotificationPayload(pub(crate) String);

impl std::fmt::Debug for NotificationPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NotificationPayload(redacted)")
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub(crate) enum NotificationFrame {
    Configure {
        enabled: bool,
    },
    Capabilities {
        capture: NotificationCapabilityState,
        popup: NotificationCapabilityState,
    },
    Start {
        user_session: NotificationCounter,
    },
    Event(NotificationHostEvent),
    Command(NotificationHostCommand),
    /// Logical handoff. Only a complete, ordered batch reaches the companion.
    #[serde(skip)]
    Recovery {
        user_session: NotificationCounter,
        origin_device_id: NodeId,
        epoch: NotificationId,
        items: Vec<NotificationFeedItemDto>,
    },
    RecoveryPart {
        user_session: NotificationCounter,
        origin_device_id: NodeId,
        epoch: NotificationId,
        offset: usize,
        total: usize,
        items: Vec<NotificationFeedItemDto>,
    },
    Stop,
    Cleared,
}

impl NotificationFrame {
    pub(crate) fn session(&self) -> Option<NotificationCounter> {
        use NotificationHostCommand as C;
        use NotificationHostEvent as E;
        match self {
            Self::Event(
                E::Ready { user_session }
                | E::Lost { user_session }
                | E::Preferences { user_session, .. }
                | E::Post { user_session, .. }
                | E::Remove { user_session, .. }
                | E::Intent { user_session, .. }
                | E::Outcome { user_session, .. }
                | E::CheckInvocation { user_session, .. },
            )
            | Self::Command(
                C::Show { user_session, .. }
                | C::Hide { user_session, .. }
                | C::ClearScope { user_session, .. }
                | C::Pending { user_session, .. }
                | C::Invoke { user_session, .. }
                | C::Result { user_session, .. }
                | C::Navigate { user_session, .. }
                | C::InvocationChecked { user_session, .. },
            )
            | Self::Start { user_session }
            | Self::Recovery { user_session, .. }
            | Self::RecoveryPart { user_session, .. } => Some(*user_session),
            _ => None,
        }
    }
}

/// Subkinds carried in `BinaryChannelKind::ClipboardChunk` (channel 6).
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum ClipboardChunkSubkind {
    /// Service -> Companion: remote clipboard representation or virtual file data.
    RemoteToCompanion = 1,
    /// Companion -> Service: local clipboard representation or pinned file stream data.
    CompanionToService = 2,
}

impl ClipboardChunkSubkind {
    pub fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            1 => Some(Self::RemoteToCompanion),
            2 => Some(Self::CompanionToService),
            _ => None,
        }
    }
}

/// Subkinds carried in `BinaryChannelKind::FileChunk` (channel 5, reserved/extensible for T5-B).
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum FileChunkSubkind {
    /// Service -> Companion: receive file write chunks.
    ReceiveWrite = 1,
    /// Companion -> Service: send file read chunks.
    SendRead = 2,
}

impl FileChunkSubkind {
    pub fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            1 => Some(Self::ReceiveWrite),
            2 => Some(Self::SendRead),
            _ => None,
        }
    }
}

/// 17-byte header for Conn #3 bulk binary chunks.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CollabChunkHeader {
    pub subkind: u8,
    pub stream_id: u64,
    pub offset_or_seq: u64,
}

impl CollabChunkHeader {
    pub fn encode(&self, payload: &[u8]) -> Result<Vec<u8>, IpcError> {
        if payload.len() > COLLAB_CHUNK_MAX_PAYLOAD {
            return Err(IpcError::FrameTooLarge {
                size: payload.len(),
                limit: COLLAB_CHUNK_MAX_PAYLOAD,
            });
        }
        let mut buf = Vec::with_capacity(COLLAB_CHUNK_HEADER_LEN + payload.len());
        buf.push(self.subkind);
        buf.extend_from_slice(&self.stream_id.to_le_bytes());
        buf.extend_from_slice(&self.offset_or_seq.to_le_bytes());
        buf.extend_from_slice(payload);
        Ok(buf)
    }

    pub(crate) fn decode_owned<T: AsRef<[u8]>>(
        mut frame: miocube_types::host_ipc::frame::BinaryPayload<T>,
    ) -> Result<(Self, miocube_types::host_ipc::frame::BinaryPayload<T>), IpcError> {
        let (header, _) = Self::decode(frame.payload())?;
        frame.advance(COLLAB_CHUNK_HEADER_LEN)?;
        Ok((header, frame))
    }

    pub fn decode(frame: &[u8]) -> Result<(Self, &[u8]), IpcError> {
        if frame.len() < COLLAB_CHUNK_HEADER_LEN {
            return Err(IpcError::ProtocolViolation(format!(
                "collab chunk frame too short: {} < {}",
                frame.len(),
                COLLAB_CHUNK_HEADER_LEN
            )));
        }
        let payload = &frame[COLLAB_CHUNK_HEADER_LEN..];
        if payload.len() > COLLAB_CHUNK_MAX_PAYLOAD {
            return Err(IpcError::FrameTooLarge {
                size: payload.len(),
                limit: COLLAB_CHUNK_MAX_PAYLOAD,
            });
        }
        let subkind = frame[0];
        let stream_id = u64::from_le_bytes(frame[1..9].try_into().expect("8-byte slice"));
        let offset_or_seq = u64::from_le_bytes(frame[9..17].try_into().expect("8-byte slice"));
        Ok((
            Self {
                subkind,
                stream_id,
                offset_or_seq,
            },
            payload,
        ))
    }
}

/// Inline (`<= 64 KiB`) or streamed (`> 64 KiB`) clipboard payload descriptor.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ClipboardPayloadRef {
    Inline { data: Vec<u8> },
    Stream { stream_id: u64, total_len: u64 },
}

/// Wire mirror of [`DragEntry`] that derives `Eq, PartialEq` for `ControlMessage`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CollabDragEntry {
    pub parent: usize,
    pub name: String,
    pub size: Option<u64>,
}

impl From<&DragEntry> for CollabDragEntry {
    fn from(value: &DragEntry) -> Self {
        Self {
            parent: value.parent,
            name: value.name.clone(),
            size: value.size,
        }
    }
}

impl From<CollabDragEntry> for DragEntry {
    fn from(value: CollabDragEntry) -> Self {
        Self {
            parent: value.parent,
            name: value.name,
            size: value.size,
        }
    }
}

/// Wire mirror of [`DragFile`] that derives `Eq, PartialEq` for `ControlMessage`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CollabDragFile {
    pub id: String,
    pub name: String,
    pub size: u64,
    pub tree_entries: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<Vec<CollabDragEntry>>,
}

impl From<&DragFile> for CollabDragFile {
    fn from(value: &DragFile) -> Self {
        Self {
            id: value.id.clone(),
            name: value.name.clone(),
            size: value.size,
            tree_entries: value.tree_entries,
            preview: value
                .preview
                .as_ref()
                .map(|entries| entries.iter().map(CollabDragEntry::from).collect()),
        }
    }
}

impl From<CollabDragFile> for DragFile {
    fn from(value: CollabDragFile) -> Self {
        Self {
            id: value.id,
            name: value.name,
            size: value.size,
            tree_entries: value.tree_entries,
            preview: value
                .preview
                .map(|entries| entries.into_iter().map(DragEntry::from).collect()),
        }
    }
}

/// Wire mirror of [`DragSelection`] that derives `Eq, PartialEq` for `ControlMessage`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CollabDragSelection {
    pub items: Vec<CollabDragFile>,
}

impl From<&DragSelection> for CollabDragSelection {
    fn from(value: &DragSelection) -> Self {
        Self {
            items: value.items.iter().map(CollabDragFile::from).collect(),
        }
    }
}

impl From<CollabDragSelection> for DragSelection {
    fn from(value: CollabDragSelection) -> Self {
        Self {
            items: value.items.into_iter().map(DragFile::from).collect(),
        }
    }
}

/// Control messages multiplexed inside `ControlMessage::CollabMessage`.
///
/// Designed to be extensible for Slice T5-B (`FileStorageBackend` RPCs) without
/// breaking the Conn #3 handshake or framing.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum CollabControl {
    Notification {
        bridge_id: u64,
        bridge_generation: u64,
        payload: NotificationPayload,
    },
    // ── Bulk stream credit & lifecycle ──────────────────────────────────────
    StreamCredit {
        stream_id: u64,
        chunks: u32,
    },
    StreamEnd {
        stream_id: u64,
        error: Option<String>,
    },
    StreamCancel {
        stream_id: u64,
        reason: String,
    },

    // ── Clipboard: Companion -> Service events ──────────────────────────────
    /// The clipboard STA has stopped. The first snapshot after startup is
    /// the Ready signal and carries its baseline.
    ClipboardUnavailable,
    ClipboardSnapshot {
        revision: u64,
        formats: Vec<Format>,
        owned: bool,
    },
    ClipboardRenderOutcome {
        ok: bool,
        error: Option<ClipboardError>,
    },

    // ── Clipboard: Service -> Companion RPCs & notifications ────────────────
    ClipboardReadRequest {
        req_id: u64,
        revision: u64,
        format: Format,
        /// Pre-allocated stream id if the Companion needs to stream `> 64 KiB`.
        stream_id: u64,
    },
    ClipboardReadResponse {
        req_id: u64,
        result: Result<ClipboardPayloadRef, ClipboardError>,
    },
    ClipboardPinFilesRequest {
        req_id: u64,
        revision: u64,
    },
    ClipboardPinFilesResponse {
        req_id: u64,
        result: Result<(u64, FileSelectionManifest), ClipboardError>,
    },
    ClipboardUnpinFiles {
        selection_id: u64,
    },
    ClipboardPinnedFileStreamOpen {
        req_id: u64,
        selection_id: u64,
        file_index: u32,
        offset: u64,
        stream_id: u64,
    },
    ClipboardPinnedFileStreamOpenResponse {
        req_id: u64,
        result: Result<u64, ClipboardError>,
    },
    ClipboardInstallDelayedRequest {
        req_id: u64,
        entry_id: u64,
        expected_revision: u64,
        formats: Vec<Format>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_manifest: Option<FileSelectionManifest>,
    },
    ClipboardInstallDelayedResponse {
        req_id: u64,
        result: Result<(), ClipboardError>,
    },
    ClipboardClearRetired,

    // ── Clipboard: Companion -> Service RPCs & notifications ────────────────
    ClipboardRenderFormatRequest {
        req_id: u64,
        entry_id: u64,
        format: Format,
        stream_id: u64,
    },
    ClipboardRenderFormatResponse {
        req_id: u64,
        result: Result<ClipboardPayloadRef, ClipboardError>,
    },
    ClipboardCheckSelectionRequest {
        req_id: u64,
        entry_id: u64,
    },
    ClipboardCheckSelectionResponse {
        req_id: u64,
        result: Result<(), ClipboardError>,
    },
    ClipboardBeginPasteRequest {
        req_id: u64,
        entry_id: u64,
        format: Format,
    },
    ClipboardBeginPasteResponse {
        req_id: u64,
        result: Result<u64, ClipboardError>,
    },
    ClipboardVirtualFileOpenRequest {
        req_id: u64,
        lease_id: u64,
        file_index: u32,
        offset: u64,
        stream_id: u64,
    },
    ClipboardVirtualFileOpenResponse {
        req_id: u64,
        result: Result<u64, ClipboardError>,
    },
    /// Consumer verdict for one open on this attachment, not the whole lease.
    ClipboardVirtualFileResult {
        lease_id: u64,
        stream_id: u64,
        result: Result<(), ClipboardError>,
    },
    ClipboardPasteLeaseRelease {
        lease_id: u64,
    },

    // ── Cross-Screen FileDrag: Service <-> Companion ────────────────────────
    DragArmEdge {
        cursor: Point,
        delta: Point,
    },
    DragClearEdge,
    /// Companion -> Service: selection could not be pinned or advertised.
    DragSelectionRejected {
        reason: String,
    },
    /// Companion -> Service: user dragged local files onto the armed screen edge.
    DragEdgeEntered {
        drag_selection_id: u64,
        cursor: Point,
        delta: Point,
        paths: Vec<String>,
    },
    /// Companion -> Service: edge drag left or aborted before handoff.
    DragEdgeCancelled {
        drag_selection_id: u64,
    },
    DragPrepareDrop {
        req_id: u64,
        drop_id: u64,
        selection: CollabDragSelection,
    },
    DragPrepareDropReply {
        req_id: u64,
        result: Result<(), String>,
    },
    DragActivateDrop {
        drop_id: u64,
    },
    DragRelease {
        drop_id: u64,
        point: Point,
    },
    /// Companion -> Service: OLE resolved the release position. Files may
    /// still be saving the drop; this only releases the pointer fence.
    DragReleaseResolved {
        drop_id: u64,
    },
    DragCancelDrop {
        drop_id: u64,
    },
    /// Companion -> Service: OLE target claimed the drop; hold remote source alive.
    DragDropClaim {
        req_id: u64,
        drop_id: u64,
    },
    DragDropClaimReply {
        req_id: u64,
        result: Result<(), String>,
    },
    /// Companion -> Service: OLE target chose destination directory; save files.
    DragDropSave {
        req_id: u64,
        drop_id: u64,
        directory: String,
    },
    DragDropSaveReply {
        req_id: u64,
        result: Result<(), String>,
    },
    /// Companion -> Service: OLE drop was cancelled or rejected after release.
    DragDropDiscard {
        drop_id: u64,
    },
    /// Companion -> Service: OLE incoming drag completed or terminated.
    DragDropEnded {
        drop_id: u64,
        accepted: bool,
    },

    /// Extensible hook for Slice T5-B (`FileStorageBackend` RPCs) without altering Conn #3 framing.
    Extension {
        req_id: Option<u64>,
        kind: String,
        payload_json: String,
    },
}

impl CollabControl {
    /// Returns the `req_id` if this message is an RPC response destined for a
    /// pending `CollabConn::call(...)` waiter.
    pub fn response_req_id(&self) -> Option<u64> {
        match self {
            Self::ClipboardReadResponse { req_id, .. }
            | Self::ClipboardPinFilesResponse { req_id, .. }
            | Self::ClipboardPinnedFileStreamOpenResponse { req_id, .. }
            | Self::ClipboardInstallDelayedResponse { req_id, .. }
            | Self::ClipboardRenderFormatResponse { req_id, .. }
            | Self::ClipboardCheckSelectionResponse { req_id, .. }
            | Self::ClipboardBeginPasteResponse { req_id, .. }
            | Self::ClipboardVirtualFileOpenResponse { req_id, .. }
            | Self::DragPrepareDropReply { req_id, .. }
            | Self::DragDropClaimReply { req_id, .. }
            | Self::DragDropSaveReply { req_id, .. } => Some(*req_id),
            _ => None,
        }
    }
}

/// One file or directory relative to the offered share root.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FileDataOfferEntry {
    pub relative_path: String,
    pub size_bytes: u64,
    pub directory: bool,
}

/// Open acknowledgement for the two Conn #4 stream directions.
/// The wire carries exactly one of `total_bytes` and `written_bytes`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum FileDataStreamOpened {
    Send { total_bytes: u64 },
    Receive { written_bytes: u64 },
}

/// Conn #4 controls use `ControlMessage::FileDataMessage`; bulk data uses
/// channel 5 with `CollabChunkHeader` and `FileChunkSubkind` on Conn #4 only.
/// An `Error` carries the same request ID as its enclosing control message.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum FileDataControl {
    HelloCapabilities {
        capabilities: Vec<String>,
        receive_dir: Option<String>,
    },
    SetReceiveDir {
        path: Option<String>,
    },
    ReceiveDirSet {
        path: Option<String>,
    },
    OfferInbound {
        task_id: String,
        peer: String,
        files: Vec<FileDataOfferEntry>,
        total_bytes: u64,
    },
    OfferDecision {
        task_id: String,
        accepted: bool,
        error: Option<String>,
    },
    OpenSendStream {
        stream_id: u64,
        task_id: String,
        entry_index: u32,
        path: String,
        offset: u64,
    },
    BindReceiveDirectory {
        task_id: String,
        directory: String,
        tree: Option<bool>,
    },
    ReceiveDirectoryBound,
    MakeTreeDirectory {
        task_id: String,
        relative_path: String,
    },
    VerifyTreeFile {
        task_id: String,
        relative_path: String,
        size: u64,
        blake3_hex: String,
    },
    TreeEntryReady,
    PublishTree {
        task_id: String,
        name: String,
    },
    TreePublished {
        saved_path: String,
    },
    OpenTrimRead {
        stream_id: u64,
        task_id: String,
        relative_path: String,
        prefix_bytes: u64,
    },
    ConfirmTrim {
        stream_id: u64,
        task_id: String,
        relative_path: String,
        bytes: u64,
        blake3_hex: String,
    },
    OpenPartialRead {
        stream_id: u64,
        task_id: String,
        relative_path: String,
        prefix_bytes: u64,
    },
    TrimPartial {
        task_id: String,
        relative_path: String,
        bytes: u64,
        blake3_hex: String,
    },
    RecoverLegacyPage {
        task_id: String,
        record: Option<serde_json::Value>,
        entries: Vec<serde_json::Value>,
        last: bool,
    },
    LegacyRecoveryProgress {
        recovered: Option<bool>,
    },
    LookupPublished {
        task_id: String,
        name: String,
        size: u64,
        tree: bool,
    },
    PublishedPath {
        path: Option<String>,
    },
    OpenSavedRead {
        stream_id: u64,
        task_id: String,
        path: String,
        receipt: miocube_types::files::FileReceipt,
    },
    SyncReceive {
        stream_id: u64,
        task_id: String,
        relative_path: String,
        offset: u64,
        close: bool,
    },
    ReceiveSynced {
        stream_id: u64,
        offset: u64,
    },
    CheckpointReceive {
        stream_id: Option<u64>,
        task_id: String,
        relative_path: String,
        offset: u64,
    },
    ReceiveCheckpointed,
    OpenTreeSendStream {
        stream_id: u64,
        share_id: String,
        entry_index: u32,
        tree_entry: u64,
        path: String,
        offset: u64,
    },
    DescribeShareEntry {
        share_id: String,
        entry_index: u32,
        path: String,
        start: u64,
    },
    ShareEntryDescription {
        size: u64,
        tree_entries: Option<u64>,
        entries: Vec<crate::file_transfer::TreeEntry>,
    },
    ReleaseShareEntries {
        share_id: String,
        indices: Vec<u32>,
    },
    ReleaseShareEntry {
        share_id: String,
        entry_index: u32,
    },
    ShareEntryReleased,
    OpenReceiveStream {
        stream_id: u64,
        task_id: String,
        relative_path: String,
        expected_bytes: u64,
        offset: u64,
    },
    StreamOpened {
        stream_id: u64,
        #[serde(flatten)]
        progress: FileDataStreamOpened,
    },
    Credit {
        stream_id: u64,
        chunks: u32,
    },
    FinishStream {
        stream_id: u64,
        blake3_hex: Option<String>,
    },
    StreamFinished {
        stream_id: u64,
        saved_path: Option<String>,
    },
    AbortStream {
        stream_id: u64,
        reason: String,
    },
    CleanupPartial {
        task_id: String,
    },
    PartialCleaned {
        task_id: String,
    },
    SubmitShare {
        peer: String,
        paths: Vec<String>,
    },
    ShareSubmitted {
        task_id: String,
    },
    Error {
        request_id: u64,
        code: String,
        message: String,
    },
}

//! Shared bounded file protocol and task state. Platform adapters own actual
//! sources and saves; a successful receipt is emitted only after `save` returns.

pub use miocube_types::files::{FileError, FileReceipt};
use miocube_types::host_ipc::{FileStateDto, FileTaskStatusDto};

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use futures_util::FutureExt;
use iroh::endpoint::Connection;
use n0_future::time::{Instant, sleep, timeout};
use p2panda_core::Hash;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio_util::sync::CancellationToken;

use crate::{
    data_stream::{CHUNK_BYTES, DataStream},
    transport_flow::{FlowEnd, classify_connection_error, classify_error},
};

#[path = "file_transfer/channel.rs"]
pub mod channel;
#[path = "file_transfer/persistence.rs"]
mod persistence;
pub use persistence::{
    Identity as TaskIdentity, ReceiptJournal, ReceiveCheckpoint, ReceivedFile,
    Record as TaskRecord, SendCheckpoint, SettledSend,
};

pub const FILE_ALPN: &[u8] = b"miocube/file/1";
/// Largest exact read/write accepted by the platform storage adapter.
/// Raw streams are byte streams; this does not change framed record limits.
pub const STORAGE_CHUNK_BYTES: usize = if cfg!(target_arch = "wasm32") {
    64 * 1024
} else {
    FILE_BODY_CHUNK_BYTES
};
pub const ACTIVE_TASKS: usize = 4;
pub const TASK_HISTORY: usize = 64;
pub const MAX_TREE_ENTRIES: u64 = 65_536;
pub const MAX_TREE_DEPTH: u16 = 128;
const MEMBER_CLOSE_WAIT: Duration = Duration::from_secs(2);

#[cfg(not(target_arch = "wasm32"))]
pub type FileFuture<'a, T, E = FileError> = Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'a>>;
#[cfg(target_arch = "wasm32")]
pub type FileFuture<'a, T, E = FileError> = Pin<Box<dyn Future<Output = Result<T, E>> + 'a>>;

/// At the selected length, verify that this read actually reached EOF and that
/// the same open handle still has the selected version. Run after hashing and
/// before opening a peer upload, then again before releasing the buffered last
/// upload batch. An empty upload is committed by opening it, so check first.
pub async fn verify_upload_source_end<R: AsyncRead + Unpin>(
    source: &mut R,
    matches_selected_version: impl AsyncFnOnce(&mut R) -> std::io::Result<bool>,
) -> std::io::Result<()> {
    let mut extra = [0];
    if source.read(&mut extra).await? != 0 || !matches_selected_version(source).await? {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file changed after selection",
        ));
    }
    Ok(())
}

/// Per-file stop codes shared by member streams and dedicated connections.
pub fn stop_code(reason: FileError) -> u32 {
    match reason {
        FileError::Cancelled => 1,
        FileError::AccessRevoked => 3,
        FileError::ServiceDisabled => 4,
        FileError::Busy => 5,
        FileError::Rejected => 6,
        _ => 2,
    }
}

pub fn stop_error(code: u64) -> Option<FileError> {
    match code {
        1 => Some(FileError::Cancelled),
        3 => Some(FileError::AccessRevoked),
        4 => Some(FileError::ServiceDisabled),
        5 => Some(FileError::Busy),
        6 => Some(FileError::Rejected),
        _ => None,
    }
}

/// Dedicated file connections retain their previous close code and reason text.
/// New peers read the text; older peers still stop without retrying code 1.
pub fn legacy_stop(code: u64, reason: &[u8]) -> (iroh::endpoint::VarInt, &[u8]) {
    match code {
        3 => (1u32.into(), b"file access revoked"),
        4 => (1u32.into(), b"file service disabled"),
        5 => (1u32.into(), b"file receiver busy"),
        6 => (1u32.into(), b"file rejected"),
        _ => (iroh::endpoint::VarInt::from_u64(code).unwrap(), reason),
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileOffer {
    /// A clipboard paste or drop must use the destination accepted by the receiving desktop.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub selected_destination: bool,
    /// Number of descendants of a selected directory (zero for an empty root).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree_entries: Option<u64>,
    pub id: String,
    pub name: String,
    pub size: u64,
    pub sha256: String,
}

pub fn is_lowercase_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

impl FileOffer {
    pub fn validate(&self) -> Result<(), FileError> {
        if !is_lowercase_hex(&self.id, 32)
            || self
                .tree_entries
                .is_some_and(|count| count > MAX_TREE_ENTRIES)
            || !(self.tree_entries.is_some() && self.sha256.is_empty()
                || is_lowercase_hex(&self.sha256, 64))
            || !is_basename(&self.name)
            || self.name.encode_utf16().count() > MAX_BASENAME
        {
            return Err(FileError::InvalidFile);
        }
        Ok(())
    }
}

pub const MAX_BASENAME: usize = 255;

pub fn is_basename(name: &str) -> bool {
    !name.is_empty()
        && !matches!(name, "." | "..")
        && !name
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\' | ':'))
}

/// Win32 lexical constraints only. Protocol length and directory policy
/// remain with the caller; a cross-platform offer need not be a Windows name.
pub fn is_windows_component(name: &str) -> bool {
    if !is_basename(name) {
        return false;
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return false;
    }
    if name.contains(['<', '>', '"', '|', '?', '*']) {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim_end()
        .to_ascii_uppercase();
    !matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) && !stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|number| {
            matches!(
                number,
                "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

/// Reserve each temporary backing file before the first write. The returned
/// permits belong to the staged selection until its last reader is gone.
/// Direct saves do not use this path. Directory totals are not file sizes.
pub fn reserve_staging<R>(
    file_sizes: impl IntoIterator<Item = u64>,
    mut reserve_file: impl FnMut(u64) -> Result<R, FileError>,
) -> Result<Vec<R>, FileError> {
    file_sizes
        .into_iter()
        .map(|size| {
            if size > miocube_types::host_ipc::MAX_STAGED_FILE_BYTES {
                return Err(FileError::InvalidFile);
            }
            reserve_file(size)
        })
        .collect()
}

#[derive(Clone, Copy)]
pub enum NameUnits {
    Bytes,
    Utf16,
}
impl NameUnits {
    pub fn len(self, name: &str) -> usize {
        match self {
            Self::Bytes => name.len(),
            Self::Utf16 => name.encode_utf16().count(),
        }
    }
}

fn stem_extension(name: &str) -> (&str, &str) {
    name.rfind('.')
        .filter(|&dot| dot > 0)
        .map_or((name, ""), |dot| name.split_at(dot))
}

/// Preserve the entire extension, shortening the stem only on a collision
/// and only at a character boundary.
fn collision_name(name: &str, sequence: u64, max: usize, units: NameUnits) -> Option<String> {
    let (stem, extension) = stem_extension(name);
    let suffix = format!(" ({sequence})");
    let allowance = max.checked_sub(units.len(extension) + suffix.len())?;
    let mut remaining = allowance;
    let mut end = 0;
    for c in stem.chars() {
        let width = match units {
            NameUnits::Bytes => c.len_utf8(),
            NameUnits::Utf16 => c.len_utf16(),
        };
        let Some(next) = remaining.checked_sub(width) else {
            break;
        };
        remaining = next;
        end += c.len_utf8();
    }
    Some(format!("{}{suffix}{extension}", &stem[..end]))
}

pub fn saved_names(
    name: &str,
    limit: usize,
    units: NameUnits,
) -> impl Iterator<Item = String> + '_ {
    saved_names_from(name, limit, units, 1)
}

/// Skip only a prefix known occupied in the current directory generation.
/// Invalidate that knowledge on deletion or external change; still reserve
/// each candidate exclusively. Sequence 1 denotes the original basename.
pub fn saved_names_from(
    name: &str,
    limit: usize,
    units: NameUnits,
    first: u64,
) -> impl Iterator<Item = String> + '_ {
    (first <= 1).then(|| name.to_owned()).into_iter().chain(
        (first.max(2)..=u64::MAX)
            .map_while(move |sequence| collision_name(name, sequence, limit, units)),
    )
}

fn valid_saved_name(original: &str, saved: &str) -> bool {
    if !is_basename(saved) || NameUnits::Utf16.len(saved) > MAX_BASENAME {
        return false;
    }
    if saved == original {
        return true;
    }
    let (_, extension) = stem_extension(original);
    let Some((_, sequence)) = saved
        .strip_suffix(extension)
        .and_then(|stem| stem.strip_suffix(')'))
        .and_then(|stem| stem.rsplit_once(" ("))
    else {
        return false;
    };
    let Ok(sequence) = sequence.parse::<u64>() else {
        return false;
    };
    sequence >= 2
        && [NameUnits::Bytes, NameUnits::Utf16]
            .into_iter()
            .any(|units| {
                // The receiver volume can fit the original name. A shorter stem
                // must be necessary at a limit that fits both actual names.
                let limit = units.len(original).max(units.len(saved));
                limit <= MAX_BASENAME
                    && collision_name(original, sequence, limit, units).as_deref() == Some(saved)
            })
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Reply {
    Ready {
        offset: u64,
    },
    TreeReady {
        next: u64,
        offset: u64,
        received: u64,
    },
    Saved {
        receipt: FileReceipt,
    },
    Failed {
        reason: FileError,
    },
}

/// A first offer retains its existing wire shape. Follow-up requests carry the
/// exact original offer and are distinct from an offer that may create a task.
#[derive(Deserialize)]
#[serde(untagged)]
pub enum FileRequest {
    FollowUp(FileFollowUp),
    Offer(FileOffer),
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FileFollowUp {
    CheckResult {
        offer: FileOffer,
    },
    CheckSender {
        task: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        guest_grant: Option<p2panda_core::Hash>,
    },
    Resume {
        offer: FileOffer,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum ReceiveResult {
    Saved { receipt: FileReceipt },
    Failed { reason: FileError },
    Pending,
    Resumable,
    Unknown,
    RestartRequired,
}

#[derive(Default)]
pub enum ReceiveCleanup {
    #[default]
    Untracked,
    Clearing,
    Publishing,
    Cleared,
    Saved {
        identity: TaskIdentity,
        receipt: FileReceipt,
    },
}

#[derive(Clone, Copy)]
pub enum FileScope {
    New,
    Original(Option<Hash>),
}

impl FileScope {
    pub fn require(self, grant: Option<Hash>) -> Result<(), FileError> {
        match self {
            Self::Original(original) if original != grant => Err(FileError::Rejected),
            _ => Ok(()),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct GuestFileOpen {
    invitation: Option<Hash>,
}

/// The guest has one selected invitation in its profile. The provider can
/// verify that exact signed grant, but must never choose one for the guest.
pub async fn open_guest_files(
    stream: &mut DataStream,
    local_invitation: Option<Hash>,
    expected: FileScope,
    permitted: impl FnOnce(Hash) -> bool,
) -> Result<Hash, FileError> {
    stream
        .write_control(&GuestFileOpen {
            invitation: local_invitation,
        })
        .await
        .map_err(wire)?;
    let reply: GuestFileOpen = stream.read_control().await.map_err(wire)?;
    let grant = reply.invitation.ok_or(FileError::Rejected)?;
    expected.require(Some(grant))?;
    if local_invitation.is_some_and(|local| local != grant) || !permitted(grant) {
        return Err(FileError::Rejected);
    }
    Ok(grant)
}

pub async fn accept_guest_files(
    stream: &mut DataStream,
    local_invitation: Option<Hash>,
    permitted: impl FnOnce(Hash) -> bool,
) -> Result<Hash, FileError> {
    let request: GuestFileOpen = stream.read_control().await.map_err(wire)?;
    let invitation = match (local_invitation, request.invitation) {
        (Some(grant), None) | (None, Some(grant)) => Some(grant),
        _ => None,
    }
    .filter(|grant| permitted(*grant));
    stream
        .write_control(&GuestFileOpen { invitation })
        .await
        .map_err(wire)?;
    if invitation.is_none() {
        let _ = stream.finish();
    }
    invitation.ok_or(FileError::Rejected)
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SenderRetention {
    Retained,
    NotRetained,
}

pub use channel::{BodyMode, FILE_BODY_CHUNK_BYTES, FileStream};

pub async fn answer_sender(
    mut stream: FileStream,
    retains: impl FnOnce(&str, Option<p2panda_core::Hash>) -> Option<bool>,
) {
    let Ok(FileFollowUp::CheckSender { task, guest_grant }) =
        stream.read_control::<FileFollowUp>().await
    else {
        return;
    };
    write_sender_retention(&mut stream, task, guest_grant, retains).await;
}

async fn write_sender_retention(
    stream: &mut FileStream,
    task: String,
    guest_grant: Option<p2panda_core::Hash>,
    retains: impl FnOnce(&str, Option<p2panda_core::Hash>) -> Option<bool>,
) {
    if !is_lowercase_hex(&task, 32) {
        return;
    }
    let Some(retained) = retains(&task, guest_grant) else {
        return;
    };
    let answer = if retained {
        SenderRetention::Retained
    } else {
        SenderRetention::NotRetained
    };
    let _ = stream.write_control(&answer).await;
    let _ = stream.finish();
}

/// Absence of a response is never evidence that the sender abandoned the task.
pub async fn sender_released<T, Open>(
    task: &TaskIdentity,
    budget: Duration,
    open: impl FnOnce(Instant) -> Open,
) -> bool
where
    Open: Future<Output = Result<(SendStream<T>, FileStream), FileError>>,
{
    let probe = async {
        let (_owner, mut stream) = open(Instant::now() + budget).await?;
        stream
            .write_control(&FileFollowUp::CheckSender {
                task: task.offer.id.clone(),
                guest_grant: task.guest_grant,
            })
            .await
            .map_err(wire)?;
        stream.finish().map_err(wire)?;
        stream.read_control::<SenderRetention>().await.map_err(wire)
    };
    matches!(
        timeout(budget, probe).await,
        Ok(Ok(SenderRetention::NotRetained))
    )
}

/// Reconcile one paused receive (or just its remaining cleared record).
/// Check the host's current authority and stop state on both sides of the probe.
/// Skip `clear_partial` only for an already-cleared record. The host forgets
/// that record durably before dropping its in-memory copy.
pub async fn reconcile_retained_receive(
    may_clean: impl Fn() -> bool,
    released: impl Future<Output = bool>,
    clear_partial: Option<impl Future<Output = Result<(), FileError>>>,
    forget_cleared: impl Future<Output = ()>,
) {
    if !may_clean() || !released.await || !may_clean() {
        return;
    }
    if let Some(clear) = clear_partial
        && (clear.await.is_err() || !may_clean())
    {
        return;
    }
    forget_cleared.await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReceiveMode {
    Offer,
    Retained,
    /// Programmatic reservations retain the public SDK's idempotent semantics.
    Direct,
}

/// The host only schedules a separate partial cleanup when the stop was not
/// already claimed by a waiting approval reservation.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FileStop {
    Unchanged,
    Signalled,
    DiscardPartial,
}

pub struct ReceiveOffer<'a> {
    pub offer: &'a FileOffer,
    mode: ReceiveMode,
    guest_grant: Option<Hash>,
}

impl FileRequest {
    /// Dedicated guest streams carry file requests directly rather than in a
    /// member pair. The existing scoped Files grant still gates this lookup.
    pub async fn transfer_or_check_sender(
        self,
        stream: &mut FileStream,
        retains: impl FnOnce(&str, Option<p2panda_core::Hash>) -> Option<bool>,
    ) -> Option<Self> {
        match self {
            Self::FollowUp(FileFollowUp::CheckSender { task, guest_grant }) => {
                write_sender_retention(stream, task, guest_grant, retains).await;
                None
            }
            request => Some(request),
        }
    }

    fn follow_up_offer(&self) -> Option<&FileOffer> {
        match self {
            Self::FollowUp(
                FileFollowUp::CheckResult { offer } | FileFollowUp::Resume { offer },
            ) => Some(offer),
            Self::Offer(_) | Self::FollowUp(FileFollowUp::CheckSender { .. }) => None,
        }
    }

    /// Only an authorized follow-up needs storage facts. A lookup can suspend:
    /// its result is not authority to disclose a receipt or resume a receive.
    pub async fn transfer_or_answer<'a, F>(
        &'a self,
        stream: &mut FileStream,
        tasks: &FileTasks,
        peer: &str,
        guest_grant: Option<Hash>,
        authorize: impl Fn() -> Result<(), FileError>,
        lookup: impl FnOnce(&'a FileOffer) -> F,
    ) -> Option<ReceiveOffer<'a>>
    where
        F: Future<Output = ReceiveCleanup>,
    {
        let facts = match (authorize(), self.follow_up_offer()) {
            (Ok(()), Some(offer)) if offer.validate().is_ok() => {
                let cleanup = lookup(offer).await;
                authorize().map(|()| cleanup)
            }
            (access, _) => access.map(|()| ReceiveCleanup::Untracked),
        };
        let (offer, mode, access) = match self {
            Self::Offer(offer) => (offer, ReceiveMode::Offer, facts.map(|_| ())),
            Self::FollowUp(FileFollowUp::Resume { offer }) => {
                let access = facts.and_then(|cleanup| match cleanup {
                    ReceiveCleanup::Cleared => Err(FileError::RestartRequired),
                    ReceiveCleanup::Clearing | ReceiveCleanup::Publishing => Err(FileError::Busy),
                    ReceiveCleanup::Untracked => Ok(None),
                    ReceiveCleanup::Saved { identity, receipt } => {
                        match tasks.saved_result(offer, peer, guest_grant, identity, receipt) {
                            ReceiveResult::Saved { receipt } => Ok(Some(receipt)),
                            ReceiveResult::Pending => Err(FileError::Busy),
                            _ => Err(FileError::UnknownTask),
                        }
                    }
                });
                let access = match access {
                    Ok(Some(receipt)) => {
                        let _ = stream.write_control(&Reply::Saved { receipt }).await;
                        let _ = stream.finish();
                        return None;
                    }
                    other => other.map(|_| ()),
                };
                (offer, ReceiveMode::Retained, access)
            }
            Self::FollowUp(FileFollowUp::CheckResult { offer }) => {
                let outcome = match facts {
                    Err(_) => ReceiveResult::Unknown,
                    Ok(ReceiveCleanup::Cleared) => ReceiveResult::RestartRequired,
                    Ok(ReceiveCleanup::Clearing | ReceiveCleanup::Publishing) => {
                        ReceiveResult::Pending
                    }
                    Ok(ReceiveCleanup::Untracked) => tasks.receive_result(offer, peer, guest_grant),
                    Ok(ReceiveCleanup::Saved { identity, receipt }) => {
                        tasks.saved_result(offer, peer, guest_grant, identity, receipt)
                    }
                };
                let _ = stream.write_control(&outcome).await;
                let _ = stream.finish();
                return None;
            }
            Self::FollowUp(FileFollowUp::CheckSender { .. }) => return None,
        };
        if let Err(reason) = access {
            let _ = stream.write_control(&Reply::Failed { reason }).await;
            let _ = stream.finish();
            return None;
        }
        Some(ReceiveOffer {
            offer,
            mode,
            guest_grant,
        })
    }
}

impl ReceiveOffer<'_> {
    pub fn retained_only(&self) -> bool {
        self.mode == ReceiveMode::Retained
    }

    /// Returns the exclusive storage owner, or the final reply to send without
    /// opening storage. The reservation joins any required cleanup first.
    pub async fn begin_preparation<'a, F>(
        &self,
        tasks: &'a FileTasks,
        peer: &str,
        require_approval: bool,
        connection: &impl FileTransport,
        reject: impl FnOnce(FileError) -> F,
    ) -> Result<ReceiveReservation<'a>, Reply>
    where
        F: Future<Output = ()>,
    {
        let reservation = tasks
            .reserve_receive(
                self.offer,
                peer,
                require_approval,
                self.mode,
                self.guest_grant,
            )
            .map_err(|reason| Reply::Failed { reason })?;
        reservation.begin_preparation(connection, reject).await
    }
}

pub trait FileSource {
    fn read_at(&mut self, offset: u64, length: usize) -> FileFuture<'_, Vec<u8>>;
}

impl<T: FileSource + ?Sized> FileSource for Box<T> {
    fn read_at(&mut self, offset: u64, length: usize) -> FileFuture<'_, Vec<u8>> {
        (**self).read_at(offset, length)
    }
}

pub async fn source_digest(source: &mut impl FileSource, size: u64) -> Result<String, FileError> {
    Ok(hex::encode(source_hash(source, size).await?.finalize()))
}

pub async fn source_hash(source: &mut impl FileSource, size: u64) -> Result<Sha256, FileError> {
    hash_source(source, size, None).await
}

/// Prove the complete candidate, including the already delivered prefix.
/// A recorded second digest is mandatory regardless of the new source adapter.
pub async fn verify_reselection(
    offer: &FileOffer,
    expected_blake3: Option<[u8; 32]>,
    source: &mut (impl FileSource + ?Sized),
    size: u64,
) -> Result<(), FileError> {
    if offer.tree_entries.is_some() || offer.size != size {
        return Err(FileError::IntegrityMismatch);
    }
    let mut extra = expected_blake3.map(|_| blake3::Hasher::new());
    let hash = hash_source(source, size, extra.as_mut()).await?;
    if hex::encode(hash.finalize()) != offer.sha256
        || extra.map(|hash| *hash.finalize().as_bytes()) != expected_blake3
    {
        return Err(FileError::IntegrityMismatch);
    }
    Ok(())
}

async fn hash_source(
    source: &mut (impl FileSource + ?Sized),
    size: u64,
    mut extra: Option<&mut blake3::Hasher>,
) -> Result<Sha256, FileError> {
    let mut hash = Sha256::new();
    let mut offset = 0;
    loop {
        let length = (size - offset).min(STORAGE_CHUNK_BYTES as u64) as usize;
        let bytes = source.read_at(offset, length).await?;
        if bytes.len() != length {
            return Err(FileError::SourceFailed);
        }
        hash.update(&bytes);
        if let Some(extra) = &mut extra {
            extra.update(&bytes);
        }
        offset += length as u64;
        if offset == size {
            return Ok(hash);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeEntry {
    pub id: u64,
    pub parent: u64,
    pub name: String,
    pub kind: TreeKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TreeKind {
    Directory,
    File { size: u64, sha256: String },
}

/// Expand just one path from a dense manifest. IDs are one-based; 0 is the
/// root, whose relative path is empty. The projection returns the parent ID,
/// basename and whether the entry is a directory. Only the selected parent
/// chain is inspected; this is not a substitute for validating the manifest.
pub fn tree_relative_path<T>(
    manifest: &[T],
    mut id: u64,
    component: impl Fn(&T) -> (usize, &str, bool),
) -> Result<PathBuf, FileError> {
    if manifest.len() as u64 > MAX_TREE_ENTRIES || id > manifest.len() as u64 {
        return Err(FileError::InvalidFile);
    }
    let mut parts = Vec::new();
    let mut max_parts = usize::from(MAX_TREE_DEPTH) + 1;
    while id != 0 {
        let (parent, name, directory) = component(&manifest[id as usize - 1]);
        if parts.is_empty() && directory {
            max_parts -= 1;
        }
        if parent >= id as usize
            || (!parts.is_empty() && !directory)
            || !is_basename(name)
            || name.encode_utf16().count() > MAX_BASENAME
            || parts.len() == max_parts
        {
            return Err(FileError::InvalidFile);
        }
        parts.push(name);
        id = parent as u64;
    }
    Ok(parts.into_iter().rev().collect())
}

struct TreeDepths {
    directories: Vec<Option<u16>>,
}

impl TreeDepths {
    fn new() -> Self {
        Self {
            directories: vec![Some(0)],
        }
    }

    fn depth(&self, entry: &TreeEntry) -> Result<Option<u16>, FileError> {
        if entry.id != self.directories.len() as u64 || entry.id > MAX_TREE_ENTRIES {
            return Err(FileError::InvalidFile);
        }
        let parent = usize::try_from(entry.parent).map_err(|_| FileError::InvalidFile)?;
        let depth = self
            .directories
            .get(parent)
            .copied()
            .flatten()
            .ok_or(FileError::InvalidFile)?;
        match &entry.kind {
            TreeKind::Directory if depth < MAX_TREE_DEPTH => Ok(Some(depth + 1)),
            TreeKind::Directory => Err(FileError::InvalidFile),
            TreeKind::File { .. } => Ok(None),
        }
    }

    fn record(&mut self, entry: &TreeEntry) -> Result<(), FileError> {
        let depth = self.depth(entry)?;
        self.directories.push(depth);
        Ok(())
    }
}

pub fn update_tree_digest(hash: &mut Sha256, entry: &TreeEntry) {
    let record = serde_json::to_vec(entry).expect("serializable tree entry");
    hash.update((record.len() as u32).to_be_bytes());
    hash.update(record);
}

/// Consume the expected inventory as the adapter walks real directory handles.
/// Include empty directories. Values are adapter-verified type and object/version
/// identities, not just file lengths. Never use foreign entries for cleanup.
pub struct TreeInventory<K, V>(BTreeMap<K, V>);

impl<K: Ord, V: Eq> TreeInventory<K, V> {
    pub fn new(expected: impl IntoIterator<Item = (K, V)>) -> Result<Self, FileError> {
        let mut entries = BTreeMap::new();
        for (key, value) in expected {
            if entries.len() as u64 >= MAX_TREE_ENTRIES || entries.insert(key, value).is_some() {
                return Err(FileError::IntegrityMismatch);
            }
        }
        Ok(Self(entries))
    }

    pub fn observe(&mut self, key: &K, actual: &V) -> Result<(), FileError> {
        if self.0.get(key) != Some(actual) {
            return Err(FileError::IntegrityMismatch);
        }
        self.0.remove(key);
        Ok(())
    }

    pub fn finish(self) -> Result<(), FileError> {
        if !self.0.is_empty() {
            return Err(FileError::IntegrityMismatch);
        }
        Ok(())
    }
}

pub trait FileSink {
    /// Walk staging before recording Publishing. An adapter with an atomic
    /// inventory check inside save_checkpoint must explicitly attest to it.
    fn verify_tree(&mut self) -> FileFuture<'_, ()> {
        Box::pin(async { Err(FileError::UnsupportedDirectory) })
    }

    /// End only a reservation whose save never started. Called after joining
    /// any in-flight save and before retaining the staging object.
    fn release_unpublished_name(&mut self) {}

    /// Namespace publication is irreversible. Only the original journal
    /// intent can settle this task if durability or receipt persistence fails.
    fn publication_committed(&self) -> bool {
        false
    }
    fn begin_entry(&mut self, _entry: &TreeEntry) -> Result<(), FileError> {
        Err(FileError::UnsupportedDirectory)
    }
    fn finish_entry(&mut self) -> FileFuture<'_, ()> {
        Box::pin(async { Err(FileError::UnsupportedDirectory) })
    }
    fn write(&mut self, offset: u64, bytes: Vec<u8>) -> FileFuture<'_, ()>;
    fn checkpoint(&mut self, _offset: u64) -> FileFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn resume<'a>(&'a mut self, _offset: u64, _prefix: &'a str) -> FileFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }
    fn persist<'a>(&'a mut self, _checkpoint: &'a ReceiveCheckpoint) -> FileFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }
    fn persist_receipt<'a>(
        &'a mut self,
        _checkpoint: &'a ReceiveCheckpoint,
        _receipt: &'a FileReceipt,
    ) -> FileFuture<'a, ()> {
        // Only durable receives call this method. Missing storage support
        // is not an acknowledgement of the publication intent.
        Box::pin(async { Err(FileError::SaveFailed) })
    }
    fn save(&mut self) -> FileFuture<'_, String>;
    fn save_checkpoint<'a>(
        &'a mut self,
        _checkpoint: &'a ReceiveCheckpoint,
    ) -> FileFuture<'a, String> {
        self.save()
    }
    fn saved_during_close(&mut self) -> FileFuture<'_, Option<String>> {
        Box::pin(async { Ok(None) })
    }
    fn local_path(&self) -> Option<&Path> {
        None
    }
    fn partial_path(&self) -> Option<PathBuf> {
        None
    }
    fn discard(&mut self) -> FileFuture<'_, ()>;
}

pub struct PartialFile<S> {
    pub offer: FileOffer,
    pub peer: String,
    pub offset: u64,
    pub sink: S,
    pub hash: Sha256,
    tree_digest: Sha256,
    tree_depths: TreeDepths,
    tree_valid: bool,
    publication_pending: bool,
    next_entry: u64,
    current_entry: Option<(TreeEntry, u64)>,
    durable: Option<DurableReceive>,
    pub receipt: Option<FileReceipt>,
}

struct DurableReceive {
    stored: Option<ReceiveCheckpoint>,
    last_write: Instant,
    verified_on_open: bool,
}

impl<S> PartialFile<S> {
    pub fn new(offer: FileOffer, peer: String, sink: S) -> Self {
        Self {
            offer,
            peer,
            offset: 0,
            sink,
            hash: Sha256::new(),
            tree_digest: Sha256::new(),
            tree_depths: TreeDepths::new(),
            tree_valid: true,
            publication_pending: false,
            next_entry: 1,
            current_entry: None,
            durable: None,
            receipt: None,
        }
    }

    pub fn durable(offer: FileOffer, peer: String, sink: S) -> Self {
        let mut partial = Self::new(offer, peer, sink);
        partial.durable = Some(DurableReceive {
            stored: None,
            last_write: Instant::now(),
            verified_on_open: false,
        });
        partial
    }

    pub fn reopen(
        checkpoint: ReceiveCheckpoint,
        entries: Vec<TreeEntry>,
        sink: S,
        hash: Sha256,
    ) -> Self {
        let ReceiveCheckpoint {
            identity,
            offset,
            next_entry,
            current_offset,
            ..
        } = checkpoint;
        let mut partial = Self::durable(identity.offer, identity.peer, sink);
        partial.offset = offset;
        partial.hash = hash;
        partial.next_entry = next_entry;
        partial.current_entry = current_offset.map(|offset| {
            (
                entries.last().expect("validated current entry").clone(),
                offset,
            )
        });
        for entry in &entries {
            update_tree_digest(&mut partial.tree_digest, entry);
            if partial.tree_depths.record(entry).is_err() {
                partial.tree_valid = false;
                break;
            }
        }
        partial
            .durable
            .as_mut()
            .expect("durable partial")
            .verified_on_open = true;
        partial
    }

    fn sink_offset(&self) -> u64 {
        if self.offer.tree_entries.is_some() {
            self.current_entry.as_ref().map_or(0, |(_, offset)| *offset)
        } else {
            self.offset
        }
    }
}

impl<S: FileSink> PartialFile<S> {
    fn checkpoint_record(&self, tasks: &FileTasks) -> Result<ReceiveCheckpoint, FileError> {
        Ok(ReceiveCheckpoint {
            identity: tasks.durable_identity(&self.offer)?,
            offset: self.offset,
            prefix: hex::encode(self.hash.clone().finalize()),
            next_entry: self.next_entry,
            current_offset: self.current_entry.as_ref().map(|(_, offset)| *offset),
        })
    }

    async fn persist_progress(
        &mut self,
        tasks: Option<&FileTasks>,
        force: bool,
    ) -> Result<(), FileError> {
        let (Some(tasks), Some(saved)) = (tasks, &self.durable) else {
            return Ok(());
        };
        // The first chunk of each file is recoverable immediately. After
        // that, coalesce durable writes while the same file makes progress.
        if !force
            && saved.stored.as_ref().is_some_and(|previous| {
                previous.file_offset() > 0
                    && self.offset - previous.offset < 1024 * 1024
                    && saved.last_write.elapsed() < Duration::from_secs(1)
            })
        {
            return Ok(());
        }
        let checkpoint = self.checkpoint_record(tasks)?;
        self.sink.persist(&checkpoint).await?;
        let saved = self.durable.as_mut().expect("durable partial");
        saved.stored = Some(checkpoint);
        saved.last_write = Instant::now();
        Ok(())
    }
}

pub fn wire(error: std::io::Error) -> FileError {
    match classify_error(&error) {
        FlowEnd::PeerStop(code) => stop_error(code).unwrap_or(FileError::Interrupted),
        FlowEnd::AdmissionDenied => FileError::AccessRevoked,
        _ if error.kind() == std::io::ErrorKind::InvalidData => FileError::InvalidFile,
        _ => FileError::Interrupted,
    }
}

pub enum SendError {
    Failed(FileError),
    Unconfirmed(FileError),
}

impl From<FileError> for SendError {
    fn from(error: FileError) -> Self {
        Self::Failed(error)
    }
}

impl SendError {
    pub fn wire(error: std::io::Error) -> Self {
        // A transport stop explains why the reply is unavailable. The peer may
        // have already committed the file by the time the transport is closed.
        Self::Unconfirmed(wire(error))
    }

    pub fn reply(reason: FileError) -> Self {
        match reason {
            // Only our local sender can assert what was sent or confirmed.
            FileError::NotSent | FileError::ResultUnconfirmed => {
                Self::Unconfirmed(FileError::InvalidFile)
            }
            _ => Self::Failed(reason),
        }
    }

    pub fn receipt(offer: &FileOffer, receipt: FileReceipt) -> Result<FileReceipt, Self> {
        checked_receipt(offer, receipt).map_err(Self::Unconfirmed)
    }
}

/// A scoped connection is ended on both normal return and local cancellation.
/// Member flows keep their shared QUIC connection open.
pub struct SendStream<T> {
    pub(crate) connection: T,
    guest_grant: Option<Hash>,
    end: fn(&T),
}

impl<T> SendStream<T> {
    pub fn new(connection: T, guest_grant: Option<Hash>, end: fn(&T)) -> Self {
        Self {
            connection,
            guest_grant,
            end,
        }
    }
}
impl<T> Drop for SendStream<T> {
    fn drop(&mut self) {
        (self.end)(&self.connection);
    }
}

pub enum UploadProgress {
    Bytes { sent: u64, resumed: u64 },
}

pub trait UploadObserver {
    fn ready(&mut self, offset: u64) -> FileFuture<'_, ()>;
    fn update(&mut self, progress: UploadProgress);
    fn finishing(&mut self) -> FileFuture<'_, ()>;
}

#[cfg(not(target_arch = "wasm32"))]
pub trait SendJournal: Sync {
    fn save(&self, checkpoint: SendCheckpoint) -> FileFuture<'_, ()>;
}
#[cfg(target_arch = "wasm32")]
pub trait SendJournal {
    fn save(&self, checkpoint: SendCheckpoint) -> FileFuture<'_, ()>;
}

pub struct SendProgress<'a> {
    tasks: &'a FileTasks,
    offer: &'a FileOffer,
    journal: Option<&'a dyn SendJournal>,
    accepted: bool,
    commit_possible: bool,
}

impl UploadObserver for SendProgress<'_> {
    fn ready(&mut self, offset: u64) -> FileFuture<'_, ()> {
        Box::pin(async move {
            if let Some(journal) = self.journal {
                journal
                    .save(SendCheckpoint {
                        identity: self.tasks.durable_identity(self.offer)?,
                        bytes: offset,
                        resumed: offset,
                        commit_possible: false,
                        restart_required: false,
                    })
                    .await?;
            }
            self.accepted = true;
            self.update(UploadProgress::Bytes {
                sent: offset,
                resumed: offset,
            });
            Ok(())
        })
    }

    fn update(&mut self, progress: UploadProgress) {
        match progress {
            UploadProgress::Bytes { sent, resumed } => {
                self.tasks.update(&self.offer.id, |status| {
                    status.state = FileState::Transferring;
                    status.bytes = sent;
                    status.resumed_bytes = status.resumed_bytes.max(resumed);
                });
            }
        }
    }

    fn finishing(&mut self) -> FileFuture<'_, ()> {
        Box::pin(async move {
            if let Some(journal) = self.journal {
                journal
                    .save(self.tasks.send_checkpoint(self.offer, true)?)
                    .await?;
            }
            self.commit_possible = true;
            Ok(())
        })
    }
}

impl SendProgress<'_> {
    fn failure_before_commit(&self, cause: FileError) -> Option<FileError> {
        // A named stop still cannot tell us whether the receiver saved after
        // the end marker could have reached it. Before that boundary the
        // protocol cannot commit, so retain explicit cancellation/policy causes.
        (!self.commit_possible
            && matches!(
                cause,
                FileError::Cancelled
                    | FileError::AccessRevoked
                    | FileError::ServiceDisabled
                    | FileError::Busy
                    | FileError::Rejected
            ))
        .then_some(cause)
    }
}

pub trait FileUpload {
    fn transfer<'a>(
        &'a mut self,
        stream: FileStream,
        offer: &'a FileOffer,
        progress: &'a mut SendProgress<'_>,
    ) -> FileFuture<'a, FileReceipt, SendError>;
}

/// One application request per send action. A member channel handles its own
/// carrier losses; this layer never sends another Offer or Resume on a timer.
pub async fn run_send<T, Open>(
    tasks: &FileTasks,
    offer: &FileOffer,
    budget: Duration,
    resume: bool,
    mut open: impl FnMut(Instant) -> Open,
    upload: &mut impl FileUpload,
    journal: Option<&dyn SendJournal>,
) -> Result<FileReceipt, FileError>
where
    T: FileTransport,
    Open: Future<Output = Result<(SendStream<T>, FileStream), FileError>>,
{
    offer.validate()?;
    let (owner, mut stream) = match timeout(budget, open(Instant::now() + budget)).await {
        Ok(Ok(opened)) => opened,
        opened => {
            if let Ok(Err(reason)) = opened
                && (resume
                    || matches!(
                        reason,
                        FileError::Rejected
                            | FileError::AccessRevoked
                            | FileError::ServiceDisabled
                            | FileError::Busy
                    ))
            {
                tasks.update(&offer.id, |status| status.error = Some(reason));
            }
            // No offer or resume record was written. Preserve an already
            // paused task instead of treating it as an unsent first action.
            return Err(if resume {
                FileError::Paused
            } else {
                FileError::NotSent
            });
        }
    };
    tasks.bind_send_scope(&offer.id, owner.guest_grant);
    tasks.transport(&offer.id, Some(&owner.connection));
    let mut progress = SendProgress {
        tasks,
        offer,
        journal,
        accepted: false,
        commit_possible: false,
    };
    let started = if resume {
        stream
            .write_control(&FileFollowUp::Resume {
                offer: offer.clone(),
            })
            .await
    } else {
        stream.write_control(offer).await
    };
    let result = match started {
        Ok(()) => upload.transfer(stream, offer, &mut progress).await,
        Err(error) => {
            drop(stream);
            Err(SendError::wire(error))
        }
    };
    let result = match result {
        Ok(receipt) => {
            tasks.clear_transport(&offer.id);
            return Ok(receipt);
        }
        Err(SendError::Failed(reason)) => {
            tasks.clear_transport(&offer.id);
            if resume
                && matches!(
                    reason,
                    FileError::UnknownTask
                        | FileError::RestartRequired
                        | FileError::Busy
                        | FileError::Rejected
                        | FileError::AccessRevoked
                        | FileError::ServiceDisabled
                )
            {
                tasks.update(&offer.id, |status| status.error = Some(reason));
                return Err(FileError::Paused);
            }
            return Err(reason);
        }
        Err(SendError::Unconfirmed(cause)) => cause,
    };
    let cancel = tasks.token(&offer.id);
    let cause = if result == FileError::Interrupted {
        if owner.connection.member_file()
            && owner.connection.peer_error().is_none()
            && !owner.connection.finally_interrupted()
        {
            if let Some(cancel) = &cancel {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {}
                    _ = timeout(MEMBER_CLOSE_WAIT, owner.connection.closed()) => {}
                }
            } else {
                let _ = timeout(MEMBER_CLOSE_WAIT, owner.connection.closed()).await;
            }
        }
        owner.connection.peer_error().unwrap_or(result)
    } else {
        result
    };
    if cancel.as_ref().is_some_and(CancellationToken::is_cancelled) {
        tasks.clear_transport(&offer.id);
        drop(owner);
        return Err(tasks.send_stop_reason(&offer.id, progress.commit_possible));
    }
    let stopped_before_commit = progress.failure_before_commit(cause);
    let interrupted = cause == FileError::Interrupted
        && (!owner.connection.member_file() || owner.connection.finally_interrupted());
    tasks.clear_transport(&offer.id);
    drop(owner);
    if interrupted && !progress.commit_possible && (progress.accepted || resume) {
        return Err(FileError::Paused);
    }
    tasks.update(&offer.id, |status| status.state = FileState::CheckingResult);
    match lookup_result(&mut open, offer, Instant::now() + budget).await {
        ReceiveResult::Saved { receipt } => {
            checked_receipt(offer, receipt).map_err(|_| FileError::ResultUnconfirmed)
        }
        ReceiveResult::RestartRequired if resume => {
            tasks.update(&offer.id, |status| {
                status.error = Some(FileError::RestartRequired);
                status.can_check_saved = false;
            });
            Err(FileError::Paused)
        }
        ReceiveResult::RestartRequired => Err(FileError::ResultUnconfirmed),
        ReceiveResult::Failed { reason } => Err(match SendError::reply(reason) {
            SendError::Failed(reason) => reason,
            SendError::Unconfirmed(_) => FileError::ResultUnconfirmed,
        }),
        ReceiveResult::Resumable
            if stopped_before_commit.is_none() && (progress.accepted || resume) =>
        {
            Err(FileError::Paused)
        }
        ReceiveResult::Unknown | ReceiveResult::Pending | ReceiveResult::Resumable
            if resume && !progress.commit_possible && stopped_before_commit.is_none() =>
        {
            Err(FileError::Paused)
        }
        ReceiveResult::Unknown | ReceiveResult::Pending | ReceiveResult::Resumable => {
            Err(stopped_before_commit.unwrap_or(FileError::ResultUnconfirmed))
        }
    }
}

pub(crate) async fn lookup_result<T, Open>(
    open: &mut impl FnMut(Instant) -> Open,
    offer: &FileOffer,
    deadline: Instant,
) -> ReceiveResult
where
    Open: Future<Output = Result<(SendStream<T>, FileStream), FileError>>,
{
    const LOOKUP_ATTEMPTS: usize = 3;
    const RETRY_INTERVAL: Duration = Duration::from_millis(250);

    for check in 0..LOOKUP_ATTEMPTS {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let lookup = timeout(remaining, async {
            let (_owner, mut stream) = open(deadline).await?;
            stream
                .write_control(&FileFollowUp::CheckResult {
                    offer: offer.clone(),
                })
                .await
                .map_err(wire)?;
            stream.finish().map_err(wire)?;
            stream.read_control::<ReceiveResult>().await.map_err(wire)
        })
        .await;
        match lookup {
            Ok(Ok(ReceiveResult::Pending) | Err(_)) if check + 1 < LOOKUP_ATTEMPTS => {
                let delay = RETRY_INTERVAL.min(deadline.saturating_duration_since(Instant::now()));
                sleep(delay).await;
            }
            Ok(Ok(outcome)) => return outcome,
            Ok(Err(_)) | Err(_) => break,
        }
    }
    ReceiveResult::Unknown
}

#[derive(Debug, PartialEq, Eq)]
pub enum ContinueFrom {
    Resume,
    Partial,
    RestartRequired,
    Finish(Result<FileReceipt, FileError>),
    Unconfirmed,
}

/// A local stop ends this wait; only the receiver can settle the remote outcome.
fn after_result_check(
    outcome: Result<ReceiveResult, FileError>,
    commit_possible: bool,
    check_only: bool,
) -> ContinueFrom {
    let stop = match outcome {
        Ok(ReceiveResult::Saved { receipt }) => return ContinueFrom::Finish(Ok(receipt)),
        Ok(ReceiveResult::Failed { reason }) => {
            if let SendError::Failed(reason) = SendError::reply(reason) {
                return ContinueFrom::Finish(Err(reason));
            }
            None
        }
        Ok(ReceiveResult::Resumable) if check_only => return ContinueFrom::Partial,
        Ok(ReceiveResult::Resumable) => return ContinueFrom::Resume,
        Ok(ReceiveResult::RestartRequired) => return ContinueFrom::RestartRequired,
        Ok(ReceiveResult::Unknown | ReceiveResult::Pending) => None,
        Err(reason) => Some(reason),
    };
    if commit_possible || check_only {
        return ContinueFrom::Unconfirmed;
    }
    match stop {
        Some(FileError::Interrupted) => ContinueFrom::Partial,
        Some(reason) => ContinueFrom::Finish(Err(reason)),
        None => ContinueFrom::Resume,
    }
}

pub enum AfterSend {
    Keep(Option<SendCheckpoint>),
    /// Drop the source now. Only the task and its restart verdict survive.
    RestartRequired(Option<SendCheckpoint>),
    Remove,
    Done,
}

pub async fn send_file(
    stream: &mut DataStream,
    offer: &FileOffer,
    source: &mut impl FileSource,
    mut progress: impl FnMut(u64, u64),
) -> Result<FileReceipt, FileError> {
    offer.validate()?;
    stream.write_control(offer).await.map_err(wire)?;
    let mut offset = match stream.read_control::<Reply>().await.map_err(wire)? {
        Reply::Ready { offset } if offset <= offer.size => offset,
        Reply::Failed { reason } => return Err(reason),
        Reply::Saved { receipt } => return checked_receipt(offer, receipt),
        _ => return Err(FileError::InvalidFile),
    };
    let resumed = offset;
    progress(offset, resumed);
    while offset < offer.size {
        let wanted = (offer.size - offset).min(CHUNK_BYTES as u64) as usize;
        let bytes = source.read_at(offset, wanted).await?;
        if bytes.len() != wanted {
            return Err(FileError::SourceFailed);
        }
        stream.write_chunk(&bytes).await.map_err(wire)?;
        offset += bytes.len() as u64;
        progress(offset, resumed);
    }
    stream.write_chunk(&[]).await.map_err(wire)?;
    stream.finish().map_err(wire)?;
    match stream.read_control::<Reply>().await.map_err(wire)? {
        Reply::Saved { receipt } => checked_receipt(offer, receipt),
        Reply::Failed { reason } => Err(reason),
        _ => Err(FileError::InvalidFile),
    }
}

pub async fn transfer_file(
    stream: &mut FileStream,
    offer: &FileOffer,
    source: &mut impl FileSource,
    progress: &mut impl UploadObserver,
) -> Result<FileReceipt, SendError> {
    let reply = stream
        .read_control::<Reply>()
        .await
        .map_err(SendError::wire)?;
    transfer_after_preparation(stream, offer, source, progress, reply).await
}

/// Continue after FileStream::read_preparation on a negotiated resume.
pub async fn transfer_after_preparation(
    stream: &mut FileStream,
    offer: &FileOffer,
    source: &mut impl FileSource,
    progress: &mut impl UploadObserver,
    reply: Reply,
) -> Result<FileReceipt, SendError> {
    let mut offset = match reply {
        Reply::Ready { offset } if offset <= offer.size => offset,
        Reply::Failed { reason } => {
            let _ = stream.finish();
            return Err(SendError::reply(reason));
        }
        Reply::Saved { receipt } => {
            let _ = stream.finish();
            return SendError::receipt(offer, receipt);
        }
        _ => return Err(SendError::Unconfirmed(FileError::InvalidFile)),
    };
    let resumed = offset;
    progress.ready(offset).await?;
    let chunk_limit = match stream.body_mode() {
        BodyMode::RawStream => STORAGE_CHUNK_BYTES,
        BodyMode::Framed => CHUNK_BYTES,
    };
    while offset < offer.size {
        let wanted = (offer.size - offset).min(chunk_limit as u64) as usize;
        let bytes = source.read_at(offset, wanted).await?;
        if bytes.len() != wanted {
            return Err(FileError::SourceFailed.into());
        }
        stream
            .write_body_chunk(bytes)
            .await
            .map_err(SendError::wire)?;
        offset += wanted as u64;
        progress.update(UploadProgress::Bytes {
            sent: offset,
            resumed,
        });
    }
    progress.finishing().await?;
    stream.write_body_end().await.map_err(SendError::wire)?;
    stream.finish().map_err(SendError::wire)?;
    match stream
        .read_control::<Reply>()
        .await
        .map_err(SendError::wire)?
    {
        Reply::Saved { receipt } => SendError::receipt(offer, receipt),
        Reply::Failed { reason } => Err(SendError::reply(reason)),
        _ => Err(SendError::Unconfirmed(FileError::InvalidFile)),
    }
}

pub(crate) fn checked_receipt(
    offer: &FileOffer,
    receipt: FileReceipt,
) -> Result<FileReceipt, FileError> {
    if receipt.id != offer.id
        || receipt.size != offer.size
        || receipt.sha256 != offer.sha256
        || !valid_saved_name(&offer.name, &receipt.saved_name)
    {
        return Err(FileError::IntegrityMismatch);
    }
    Ok(receipt)
}

/// Common receive owner: both platform adapters use these exact cancellation,
/// interruption, committed-receipt and cleanup-before-terminal transitions.
pub async fn run_receive<S: FileSink>(
    stream: &mut FileStream,
    partial: &mut PartialFile<S>,
    tasks: &FileTasks,
    connection: &impl FileTransport,
    resume: bool,
) -> Result<FileReceipt, FileError> {
    let id = partial.offer.id.clone();
    if partial.publication_pending {
        tasks.update(&id, |status| status.state = FileState::Paused);
        connection.abort(
            stop_code(FileError::Interrupted),
            b"file publication pending",
        );
        return Err(FileError::Paused);
    }
    #[cfg(not(target_arch = "wasm32"))]
    #[cfg(feature = "nat-lab-test-hooks")]
    if partial.receipt.is_none()
        && tasks
            .take_dropped_reply(&partial.offer, TestReply::Ready)
            .is_some()
    {
        tasks.update(&id, |status| status.state = FileState::Interrupted);
        connection.abort(2, b"file test: lost ready");
        return Err(FileError::Interrupted);
    }
    let cancel = tasks.token(&id).ok_or(FileError::UnknownTask)?;
    tasks.transport(&id, Some(connection));
    let result = {
        let work = async {
            if let Some(receipt) = &partial.receipt {
                return Ok(receipt.clone());
            }
            let verified = partial
                .durable
                .as_mut()
                .is_some_and(|durable| std::mem::take(&mut durable.verified_on_open));
            if resume && !verified {
                let offset = partial.sink_offset();
                let prefix = hex::encode(partial.hash.clone().finalize());
                partial.sink.resume(offset, &prefix).await?;
            }
            partial.persist_progress(Some(tasks), true).await?;
            tasks.update(&id, |status| {
                status.state = FileState::Transferring;
                status.resumed_bytes = status.resumed_bytes.max(partial.offset);
            });
            save_file(stream, partial, Some(tasks), |bytes, saving| {
                tasks.update(&id, |status| {
                    status.bytes = bytes;
                    status.state = if saving {
                        FileState::Saving
                    } else {
                        FileState::Transferring
                    };
                });
                #[cfg(all(feature = "nat-lab-test-hooks", not(target_arch = "wasm32")))]
                if !saving && let Some(permanent) = tasks.take_transfer_cut(&id, bytes) {
                    connection.cut_carrier(permanent);
                }
            })
            .await
        }
        .fuse();
        let cancelled = cancel.cancelled().fuse();
        let peer_stopped = async {
            connection.closed().await;
            match connection.peer_error() {
                Some(reason) => reason,
                None => futures_util::future::pending().await,
            }
        }
        .fuse();
        futures_util::pin_mut!(work, cancelled, peer_stopped);
        futures_util::select_biased! { _ = cancelled => Err(tasks.stop_reason(&id)),
        reason = peer_stopped => Err(reason), result = work => result }
    };
    let member_channel_stayed_open = if result == Err(FileError::Interrupted)
        && partial.receipt.is_none()
        && !cancel.is_cancelled()
        && connection.member_file()
        && connection.peer_error().is_none()
        && !connection.finally_interrupted()
    {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => false,
            closed = timeout(MEMBER_CLOSE_WAIT, connection.closed()) => closed.is_err(),
        }
    } else {
        false
    };
    let mut result = if let Some(receipt) = &partial.receipt {
        Ok(receipt.clone())
    } else if cancel.is_cancelled() {
        Err(tasks.stop_reason(&id))
    } else if let Some(reason) = connection.peer_error() {
        Err(reason)
    } else {
        result
    };
    tasks.clear_transport(&id);
    if result.is_err() && partial.durable.is_some() {
        match partial.sink.saved_during_close().await {
            Ok(Some(saved_name)) => {
                let receipt = FileReceipt {
                    id: id.clone(),
                    size: partial.offset,
                    sha256: partial.offer.sha256.clone(),
                    saved_name,
                };
                partial.receipt = Some(receipt.clone());
                result = Ok(receipt);
            }
            Ok(None) if !partial.sink.publication_committed() => {
                partial.sink.release_unpublished_name();
            }
            Ok(None) => {}
            Err(reason) => result = Err(reason),
        }
    }
    if let Ok(receipt) = &result
        && partial.durable.is_some()
    {
        let persisted = match partial.checkpoint_record(tasks) {
            Ok(checkpoint) => partial.sink.persist_receipt(&checkpoint, receipt).await,
            Err(reason) => Err(reason),
        };
        if let Err(reason) = persisted {
            tracing::warn!(?reason, "file receipt persistence failed after publication");
            // Successful save is itself proof of publication, even for
            // adapters without a separate post-rename failure state.
            partial.publication_pending = true;
            partial.receipt = None;
            result = Err(reason);
        }
    }
    if result.is_err() && (partial.publication_pending || partial.sink.publication_committed()) {
        partial.publication_pending = true;
        // Do not send a terminal failure or replace Publishing with a
        // checkpoint for a staging name that no longer belongs to us.
        tasks.update(&id, |status| {
            status.state = FileState::Paused;
            status.error = Some(FileError::SaveFailed);
            status.local_path = None;
        });
        connection.abort(
            stop_code(FileError::Interrupted),
            b"file publication pending",
        );
        return Err(FileError::Paused);
    }
    let pause = result == Err(FileError::Interrupted)
        && (cancel.is_cancelled()
            || !connection.member_file()
            || connection.finally_interrupted()
            || member_channel_stayed_open);
    if pause {
        let offset = partial.sink_offset();
        let saved = if partial.durable.is_some() {
            match partial.persist_progress(Some(tasks), true).await {
                Ok(()) => partial.sink.checkpoint(offset).await,
                Err(reason) => Err(reason),
            }
        } else {
            partial.sink.checkpoint(offset).await
        };
        if saved.is_ok() {
            tasks.update(&id, |status| {
                status.state = FileState::Paused;
                status.error = None;
                status.local_path = partial.sink.partial_path();
            });
            if connection.member_file() && !connection.finally_interrupted() {
                connection.abort(stop_code(FileError::Interrupted), b"file receive paused");
            }
            return Err(FileError::Paused);
        }
        result = Err(FileError::SaveFailed);
    }
    if let Err(reason) = result {
        if reason == FileError::Cancelled {
            tasks.update(&id, |status| status.state = FileState::Cancelling);
        }
        if partial.sink.discard().await.is_err() {
            result = Err(FileError::SaveFailed);
        }
    }
    // Publish the receiver's truth independently of the original stream. A
    // lost reply must not keep this receipt hidden from a follow-up lookup.
    tasks.finish_receive(
        &partial.offer,
        &partial.peer,
        partial.sink.local_path(),
        &result,
    );
    #[cfg(not(target_arch = "wasm32"))]
    #[cfg(feature = "nat-lab-test-hooks")]
    if result.is_ok() {
        match tasks.take_dropped_reply(&partial.offer, TestReply::Saved) {
            Some(TestReply::Saved) => {
                connection.abort(2, b"file test: lost saved receipt");
                return result;
            }
            Some(TestReply::HoldSaved) => {
                // A fixture can withdraw the actual file service after
                // publication, without letting this reply out first.
                let _ = timeout(Duration::from_secs(5), connection.closed()).await;
                return result;
            }
            _ => {}
        }
    }
    let reply = match &result {
        Ok(receipt) => Reply::Saved {
            receipt: receipt.clone(),
        },
        Err(reason) => Reply::Failed { reason: *reason },
    };
    let _ = stream.write_control(&reply).await;
    let _ = stream.finish();
    result
}

/// Preparation owns a sink before it can publish a partial. Rejection must
/// await that sink's cleanup and preserve a storage error on both platforms.
pub async fn reject_prepared<S: FileSink>(
    sink: &mut S,
    tasks: &FileTasks,
    id: &str,
    reason: FileError,
) -> FileError {
    let reason = if sink.discard().await.is_err() {
        FileError::SaveFailed
    } else {
        reason
    };
    tasks.finish(id, &Err(reason));
    reason
}

/// A retained, inactive partial has no network future to observe cancellation
/// or expiry. Its service owner joins real cleanup before publishing a result.
pub async fn discard_partial<S: FileSink>(
    partial: &mut PartialFile<S>,
    tasks: &FileTasks,
    reason: FileError,
) {
    // A concurrent cancellation can have retained a reference while the
    // receive owner was publishing. It cannot turn a pending intent into Failed.
    if partial.publication_pending
        || (partial.receipt.is_none() && partial.sink.publication_committed())
    {
        return;
    }
    let id = partial.offer.id.clone();
    let result = if let Some(receipt) = &partial.receipt {
        Ok(receipt.clone())
    } else if partial.sink.discard().await.is_err() {
        Err(FileError::SaveFailed)
    } else {
        Err(tasks
            .status_for(&id)
            .filter(|status| status.state == FileState::Failed)
            .and_then(|status| status.error)
            .unwrap_or(reason))
    };
    tasks.finish_receive(
        &partial.offer,
        &partial.peer,
        partial.sink.local_path(),
        &result,
    );
}

/// Reject only this owned offer. A retained committed file with the same id
/// but different metadata belongs to an older transfer and is never deleted
/// or reused as the new offer's receipt. Return whether this partial was removed.
pub async fn reject_owned_partial<S: FileSink>(
    partial: &mut PartialFile<S>,
    tasks: &FileTasks,
    offer: &FileOffer,
    peer: &str,
    reason: FileError,
) -> bool {
    if partial.offer != *offer || partial.peer != peer {
        tasks.fail_receive(&offer.id, reason);
        return false;
    }
    let remove = partial.receipt.is_none()
        && !partial.publication_pending
        && !partial.sink.publication_committed();
    discard_partial(partial, tasks, reason).await;
    remove
}

pub async fn receive_file<S: FileSink>(
    stream: &mut DataStream,
    partial: &mut PartialFile<S>,
    mut progress: impl FnMut(u64, bool),
) -> Result<FileReceipt, FileError> {
    let receipt = if let Some(receipt) = &partial.receipt {
        receipt.clone()
    } else {
        stream
            .write_control(&Reply::Ready {
                offset: partial.offset,
            })
            .await
            .map_err(wire)?;
        loop {
            let bytes = stream.read_chunk().await.map_err(wire)?;
            if bytes.is_empty() {
                break;
            }
            let end = partial
                .offset
                .checked_add(bytes.len() as u64)
                .ok_or(FileError::InvalidFile)?;
            if end > partial.offer.size {
                return Err(FileError::InvalidFile);
            }
            let mut hash = partial.hash.clone();
            hash.update(&bytes);
            partial.sink.write(partial.offset, bytes).await?;
            partial.hash = hash;
            partial.offset = end;
            progress(end, false);
        }
        if partial.offset != partial.offer.size
            || hex::encode(partial.hash.clone().finalize()) != partial.offer.sha256
        {
            return Err(FileError::IntegrityMismatch);
        }
        progress(partial.offset, true);
        let saved_name = partial.sink.save().await?;
        let receipt = FileReceipt {
            id: partial.offer.id.clone(),
            size: partial.offset,
            sha256: partial.offer.sha256.clone(),
            saved_name,
        };
        partial.receipt = Some(receipt.clone());
        receipt
    };
    stream
        .write_control(&Reply::Saved {
            receipt: receipt.clone(),
        })
        .await
        .map_err(wire)?;
    stream.finish().map_err(wire)?;
    Ok(receipt)
}

async fn save_file<S: FileSink>(
    stream: &mut FileStream,
    partial: &mut PartialFile<S>,
    tasks: Option<&FileTasks>,
    mut progress: impl FnMut(u64, bool),
) -> Result<FileReceipt, FileError> {
    if let Some(receipt) = &partial.receipt {
        return Ok(receipt.clone());
    }
    if let Some(count) = partial.offer.tree_entries {
        receive_tree(stream, partial, count, tasks, &mut progress).await?;
        partial.sink.verify_tree().await?;
    } else {
        receive_plain(stream, partial, tasks, &mut progress).await?;
    }
    progress(partial.offset, true);
    let saved_name = if let Some(tasks) = tasks
        && partial.durable.is_some()
    {
        let checkpoint = partial.checkpoint_record(tasks)?;
        // Only coalesce the last progress fence, never the initial intent,
        // interruption, tree transitions, publication or durable receipt.
        if partial.durable.as_ref().and_then(|d| d.stored.as_ref()) != Some(&checkpoint) {
            partial.persist_progress(Some(tasks), true).await?;
        }
        partial.sink.save_checkpoint(&checkpoint).await?
    } else {
        partial.sink.save().await?
    };
    let receipt = FileReceipt {
        id: partial.offer.id.clone(),
        size: partial.offset,
        sha256: partial.offer.sha256.clone(),
        saved_name,
    };
    partial.receipt = Some(receipt.clone());
    Ok(receipt)
}

async fn receive_plain<S: FileSink>(
    stream: &mut FileStream,
    partial: &mut PartialFile<S>,
    tasks: Option<&FileTasks>,
    mut progress: impl FnMut(u64, bool),
) -> Result<(), FileError> {
    stream
        .write_control(&Reply::Ready {
            offset: partial.offset,
        })
        .await
        .map_err(wire)?;
    match stream.body_mode() {
        BodyMode::RawStream => {
            while partial.offset < partial.offer.size {
                let remaining =
                    (partial.offer.size - partial.offset).min(STORAGE_CHUNK_BYTES as u64) as usize;
                let bytes = stream.read_body_chunk(remaining).await.map_err(wire)?;
                if bytes.is_empty() {
                    return Err(FileError::Interrupted);
                }
                let end = partial
                    .offset
                    .checked_add(bytes.len() as u64)
                    .ok_or(FileError::InvalidFile)?;
                if end > partial.offer.size {
                    return Err(FileError::InvalidFile);
                }
                // Hash only a successfully saved chunk. Failed writes are terminal;
                // a transport interruption retains this exact sink and prefix hash.
                let mut hash = partial.hash.clone();
                hash.update(&bytes);
                partial.sink.write(partial.offset, bytes).await?;
                partial.hash = hash;
                partial.offset = end;
                partial.persist_progress(tasks, false).await?;
                progress(end, false);
            }
            stream.read_body_end().await.map_err(wire)?;
        }
        BodyMode::Framed => loop {
            let bytes = stream.read_body_chunk(CHUNK_BYTES).await.map_err(wire)?;
            if bytes.is_empty() {
                break;
            }
            let end = partial
                .offset
                .checked_add(bytes.len() as u64)
                .ok_or(FileError::InvalidFile)?;
            if end > partial.offer.size {
                return Err(FileError::InvalidFile);
            }
            // Hash only a successfully saved chunk. Failed writes are terminal;
            // a transport interruption retains this exact sink and prefix hash.
            let mut hash = partial.hash.clone();
            hash.update(&bytes);
            partial.sink.write(partial.offset, bytes).await?;
            partial.hash = hash;
            partial.offset = end;
            partial.persist_progress(tasks, false).await?;
            progress(end, false);
        },
    }
    if partial.offset != partial.offer.size
        || hex::encode(partial.hash.clone().finalize()) != partial.offer.sha256
    {
        return Err(FileError::IntegrityMismatch);
    }
    Ok(())
}

// A root owns one FileTasks slot. A member is identified by (root task, entry id).
// Only the final root receipt denotes publication in the user's directory.
async fn receive_tree<S: FileSink>(
    stream: &mut FileStream,
    partial: &mut PartialFile<S>,
    count: u64,
    tasks: Option<&FileTasks>,
    mut progress: impl FnMut(u64, bool),
) -> Result<(), FileError> {
    if count > MAX_TREE_ENTRIES || !partial.tree_valid {
        return Err(FileError::InvalidFile);
    }
    stream
        .write_control(&Reply::TreeReady {
            next: partial.next_entry,
            offset: partial
                .current_entry
                .as_ref()
                .map_or(0, |(_, offset)| *offset),
            received: partial.offset,
        })
        .await
        .map_err(wire)?;
    let chunk_limit = match stream.body_mode() {
        BodyMode::RawStream => STORAGE_CHUNK_BYTES,
        BodyMode::Framed => CHUNK_BYTES,
    };
    while partial.next_entry <= count {
        let entry: TreeEntry = stream.read_control().await.map_err(wire)?;
        if entry.id != partial.next_entry || entry.parent >= entry.id || !is_basename(&entry.name) {
            return Err(FileError::InvalidFile);
        }
        let (size, digest) = match &entry.kind {
            TreeKind::Directory => (0, None),
            TreeKind::File { size, sha256 }
                if sha256.len() == 64 && hex::decode(sha256).is_ok() =>
            {
                (*size, Some(sha256))
            }
            _ => return Err(FileError::InvalidFile),
        };
        let mut offset = match &partial.current_entry {
            Some((current, offset)) if current == &entry => *offset,
            Some(_) => return Err(FileError::InvalidFile),
            None => {
                let depth = partial.tree_depths.depth(&entry)?;
                if size > partial.offer.size - partial.offset {
                    return Err(FileError::InvalidFile);
                }
                partial.sink.begin_entry(&entry)?;
                partial.tree_depths.directories.push(depth);
                update_tree_digest(&mut partial.tree_digest, &entry);
                partial.current_entry = Some((entry.clone(), 0));
                partial.hash = Sha256::new();
                partial.persist_progress(tasks, true).await?;
                0
            }
        };
        while offset < size {
            let max_bytes = (size - offset).min(chunk_limit as u64) as usize;
            let bytes = stream.read_body_chunk(max_bytes).await.map_err(wire)?;
            if bytes.is_empty() || bytes.len() as u64 > size - offset {
                return Err(FileError::InvalidFile);
            }
            let length = bytes.len() as u64;
            let mut hash = partial.hash.clone();
            hash.update(&bytes);
            partial.sink.write(offset, bytes).await?;
            partial.hash = hash;
            offset += length;
            partial.current_entry.as_mut().expect("active entry").1 = offset;
            partial.offset += length;
            partial.persist_progress(tasks, false).await?;
            progress(partial.offset, false);
        }
        if digest.is_some_and(|d| &hex::encode(partial.hash.clone().finalize()) != d) {
            return Err(FileError::IntegrityMismatch);
        }
        partial.sink.finish_entry().await?;
        partial.current_entry = None;
        partial.next_entry = partial
            .next_entry
            .checked_add(1)
            .ok_or(FileError::InvalidFile)?;
        partial.persist_progress(tasks, true).await?;
    }
    stream.read_body_end().await.map_err(wire)?;
    if partial.offset != partial.offer.size {
        return Err(FileError::InvalidFile);
    }
    if !partial.offer.sha256.is_empty()
        && hex::encode(partial.tree_digest.clone().finalize()) != partial.offer.sha256
    {
        return Err(FileError::IntegrityMismatch);
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FileState {
    AwaitingApproval,
    Preparing,
    Transferring,
    Interrupted,
    Paused,
    Saving,
    CheckingResult,
    Cancelling,
    Complete,
    NotSent,
    ResultUnconfirmed,
    Failed,
    Cancelled,
}
impl FileState {
    pub fn active(self) -> bool {
        self != Self::Paused && !self.terminal()
    }

    pub fn terminal(self) -> bool {
        matches!(
            self,
            Self::Complete
                | Self::NotSent
                | Self::ResultUnconfirmed
                | Self::Failed
                | Self::Cancelled
        )
    }
}

/// Validate and take one entire selection before any worker acquires a task
/// slot. Each lane is sequential; different lanes can use ACTIVE_TASKS slots.
pub struct ShareBatch<T> {
    items: Vec<T>,
    families: Vec<String>,
}

impl<T> ShareBatch<T> {
    pub fn admit(items: Vec<T>, describe: impl Fn(&T) -> (&str, &str)) -> Result<Self, FileError> {
        if items.is_empty() {
            return Err(FileError::InvalidFile);
        }
        let mut ids = BTreeSet::new();
        let mut families = Vec::with_capacity(items.len());
        let mut serialize = false;
        for item in &items {
            let (id, name) = describe(item);
            if !is_lowercase_hex(id, 32)
                || !ids.insert(id)
                || !is_basename(name)
                || name.encode_utf16().count() > MAX_BASENAME
            {
                return Err(FileError::InvalidFile);
            }
            // Inserting even the widest numeric suffix can truncate the stem.
            serialize |= name.len() + 23 > MAX_BASENAME;
            let name = name.to_lowercase();
            let (mut stem, extension) = stem_extension(&name);
            while let Some((base, n)) = stem.strip_suffix(')').and_then(|s| s.rsplit_once(" (")) {
                if n.parse::<u64>().is_err() {
                    break;
                }
                stem = base;
            }
            families.push(format!("{stem}{extension}"));
        }
        if serialize {
            families.fill(String::new());
        }
        Ok(Self { items, families })
    }

    pub fn items(&self) -> &[T] {
        &self.items
    }

    pub fn into_lanes(self) -> Vec<VecDeque<(usize, T)>> {
        let mut indices = BTreeMap::new();
        let mut lanes = Vec::new();
        for (index, (family, item)) in self.families.into_iter().zip(self.items).enumerate() {
            let lane = *indices.entry(family).or_insert_with(|| {
                lanes.push(VecDeque::new());
                lanes.len() - 1
            });
            lanes[lane].push_back((index, item));
        }
        lanes
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RetainedAction {
    Resume,
    CheckSaved,
    Abandon,
    ClearPartial,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FileTaskStatus {
    pub id: String,
    pub direction: String,
    pub peer: String,
    pub name: String,
    pub directory: bool,
    pub size: u64,
    pub bytes: u64,
    pub state: FileState,
    pub attempts: u32,
    pub resumed_bytes: u64,
    pub receipt: Option<FileReceipt>,
    /// The receiver's own location: staging while paused, final after save.
    #[serde(serialize_with = "serialize_local_path")]
    pub local_path: Option<PathBuf>,
    pub error: Option<FileError>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub can_check_saved: bool,
    pub transport: Option<serde_json::Value>,
}
impl FileTaskStatus {
    pub fn new(id: String, direction: &str, peer: String, name: String, size: u64) -> Self {
        Self {
            id,
            direction: direction.into(),
            peer,
            name,
            directory: false,
            size,
            bytes: 0,
            state: FileState::Preparing,
            attempts: 0,
            resumed_bytes: 0,
            receipt: None,
            local_path: None,
            error: None,
            can_check_saved: false,
            transport: None,
        }
    }

    /// Retire the copy held by a share after successful local removal.
    /// Keep a drop's already settled result; hidden rows must not pin history.
    pub fn retire_share_item(&mut self, drop_result: bool) {
        if drop_result && (self.state.terminal() || self.can_check_saved) {
            return;
        }
        self.state = FileState::Cancelled;
        self.error = Some(FileError::Cancelled);
        self.can_check_saved = false;
        self.receipt = None;
        self.local_path = None;
        self.transport = None;
    }

    fn removable(&self) -> bool {
        self.state == FileState::Paused || (self.direction == "send" && self.state.terminal())
    }

    /// Whether a retained send still has any use for an open source.
    pub fn retain_source(&self) -> bool {
        self.direction == "send"
            && (self.state.active()
                || matches!(self.state, FileState::Paused | FileState::ResultUnconfirmed))
            && self.error != Some(FileError::RestartRequired)
    }

    /// The completed receive location on this node, if the adapter has one.
    pub fn saved_receive_path(&self) -> Option<&Path> {
        if self.state == FileState::Complete && self.direction == "receive" {
            self.local_path.as_deref()
        } else {
            None
        }
    }
}

impl From<FileState> for FileStateDto {
    fn from(state: FileState) -> Self {
        match state {
            FileState::AwaitingApproval => Self::AwaitingApproval,
            FileState::Preparing => Self::Preparing,
            FileState::Transferring => Self::Transferring,
            FileState::Interrupted => Self::Interrupted,
            FileState::Paused => Self::Paused,
            FileState::Saving => Self::Saving,
            FileState::CheckingResult => Self::CheckingResult,
            FileState::Cancelling => Self::Cancelling,
            FileState::Complete => Self::Complete,
            FileState::NotSent => Self::NotSent,
            FileState::ResultUnconfirmed => Self::ResultUnconfirmed,
            FileState::Failed => Self::Failed,
            FileState::Cancelled => Self::Cancelled,
        }
    }
}

impl From<FileStateDto> for FileState {
    fn from(dto: FileStateDto) -> Self {
        match dto {
            FileStateDto::AwaitingApproval => Self::AwaitingApproval,
            FileStateDto::Preparing => Self::Preparing,
            FileStateDto::Transferring => Self::Transferring,
            FileStateDto::Interrupted => Self::Interrupted,
            FileStateDto::Paused => Self::Paused,
            FileStateDto::Saving => Self::Saving,
            FileStateDto::CheckingResult => Self::CheckingResult,
            FileStateDto::Cancelling => Self::Cancelling,
            FileStateDto::Complete => Self::Complete,
            FileStateDto::NotSent => Self::NotSent,
            FileStateDto::ResultUnconfirmed => Self::ResultUnconfirmed,
            FileStateDto::Failed => Self::Failed,
            FileStateDto::Cancelled => Self::Cancelled,
        }
    }
}

impl From<&FileTaskStatus> for FileTaskStatusDto {
    fn from(task: &FileTaskStatus) -> Self {
        Self {
            id: task.id.clone(),
            direction: task.direction.clone(),
            peer: task.peer.clone(),
            name: task.name.clone(),
            directory: task.directory,
            size: task.size,
            bytes: task.bytes,
            state: task.state.into(),
            attempts: task.attempts,
            resumed_bytes: task.resumed_bytes,
            receipt: task.receipt.clone(),
            local_path: task.local_path.clone(),
            error: task.error,
            can_check_saved: task.can_check_saved,
            transport: task.transport.clone(),
        }
    }
}

impl From<FileTaskStatusDto> for FileTaskStatus {
    fn from(dto: FileTaskStatusDto) -> Self {
        Self {
            id: dto.id,
            direction: dto.direction,
            peer: dto.peer,
            name: dto.name,
            directory: dto.directory,
            size: dto.size,
            bytes: dto.bytes,
            state: dto.state.into(),
            attempts: dto.attempts,
            resumed_bytes: dto.resumed_bytes,
            receipt: dto.receipt,
            local_path: dto.local_path,
            error: dto.error,
            can_check_saved: dto.can_check_saved,
            transport: dto.transport,
        }
    }
}

fn serialize_local_path<S: serde::Serializer>(
    path: &Option<PathBuf>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    path.as_deref().and_then(Path::to_str).serialize(serializer)
}

/// File tasks may interrupt only the transport which owns their current attempt.
pub trait FileTransport: Clone + Send + Sync + 'static {
    fn status(&self) -> serde_json::Value;
    fn abort(&self, code: u32, reason: &[u8]);
    fn peer_error(&self) -> Option<FileError>;
    fn peer_stop(&self) -> Option<u64> {
        None
    }
    fn finally_interrupted(&self) -> bool {
        false
    }
    fn member_file(&self) -> bool {
        false
    }
    fn cut_carrier(&self, _permanent: bool) {
        self.abort(2, b"file connection interrupted");
    }
    fn closed(&self) -> impl std::future::Future<Output = ()> + Send;
}

impl FileTransport for Connection {
    fn status(&self) -> serde_json::Value {
        path_status(self)
    }
    fn abort(&self, code: u32, reason: &[u8]) {
        let (code, reason) = legacy_stop(u64::from(code), reason);
        self.close(code, reason);
    }
    fn peer_error(&self) -> Option<FileError> {
        peer_error(self)
    }
    async fn closed(&self) {
        self.closed().await;
    }
}

struct FileActivity {
    abort: Box<dyn Fn(u32, &[u8]) + Send + Sync>,
    status: Box<dyn Fn() -> serde_json::Value + Send + Sync>,
    cut: Box<dyn Fn(bool) + Send + Sync>,
}

/// Identity of one execution, independent of the reusable task id.
/// The final snapshot outlives removal, eviction and later resumes.
#[derive(Clone)]
pub struct SendAttempt {
    id: String,
    settled: Arc<OnceLock<FileTaskStatus>>,
}

struct Entry {
    status: FileTaskStatus,
    attempt: Option<SendAttempt>,
    cancel: CancellationToken,
    connection: Option<FileActivity>,
    touched: n0_future::time::Instant,
    approval: Option<Arc<Approval>>,
    offer: Option<FileOffer>,
    receive_owner: bool,
    removing: bool,
    retained_send: bool,
    guest_grant: Option<p2panda_core::Hash>,
}
impl Entry {
    fn bind_attempt(&mut self) -> SendAttempt {
        let attempt = SendAttempt {
            id: self.status.id.clone(),
            settled: Arc::default(),
        };
        self.attempt = Some(attempt.clone());
        attempt
    }

    fn owns(&self, attempt: &SendAttempt) -> bool {
        self.status.id == attempt.id
            && self
                .attempt
                .as_ref()
                .is_some_and(|active| Arc::ptr_eq(&active.settled, &attempt.settled))
    }

    fn send_checkpoint(&self, offer: &FileOffer, commit_possible: bool) -> SendCheckpoint {
        let restart_required = self.status.error == Some(FileError::RestartRequired);
        SendCheckpoint {
            identity: self.identity(offer),
            bytes: self.status.bytes,
            resumed: self.status.resumed_bytes,
            commit_possible: commit_possible && !restart_required,
            restart_required,
        }
    }

    fn identity(&self, offer: &FileOffer) -> TaskIdentity {
        TaskIdentity {
            guest_grant: self.guest_grant,
            ..TaskIdentity::from_task(offer, &self.status)
        }
    }
}
struct Approval {
    decision: Mutex<Option<bool>>,
    ready: CancellationToken,
}
#[cfg(not(target_arch = "wasm32"))]
#[cfg(feature = "nat-lab-test-hooks")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestReply {
    Ready,
    Saved,
    HoldSaved,
}

#[derive(Default)]
struct TaskSignals {
    changes: tokio::sync::watch::Sender<u64>,
    receipts: tokio::sync::watch::Sender<u64>,
    quarantined: BTreeSet<String>,
}

impl TaskSignals {
    fn publish(&self) {
        self.changes
            .send_modify(|value| *value = value.wrapping_add(1));
    }

    fn settled(&self, status: &FileTaskStatus) {
        self.publish();
        if status.direction == "receive"
            && !status.directory
            && status.state == FileState::Complete
            && status.receipt.is_some()
        {
            self.receipts
                .send_modify(|value| *value = value.wrapping_add(1));
        }
    }
}

#[derive(Default)]
pub struct FileTasks(
    Mutex<VecDeque<Entry>>,
    TaskSignals,
    #[cfg(not(target_arch = "wasm32"))]
    #[cfg(feature = "nat-lab-test-hooks")]
    Mutex<Option<(String, TestReply)>>,
    #[cfg(all(feature = "nat-lab-test-hooks", not(target_arch = "wasm32")))]
    Mutex<Option<TransferCut>>,
);

#[cfg(all(feature = "nat-lab-test-hooks", not(target_arch = "wasm32")))]
struct TransferCut {
    name: String,
    after: u64,
    permanent: bool,
}

/// One connection owns a receive from its approval reservation until platform
/// preparation and I/O have returned. A duplicate never acquires task mutation
/// or storage ownership, including while an asynchronous sink is opening.
pub struct ReceiveReservation<'a> {
    tasks: &'a FileTasks,
    id: String,
    cancel: CancellationToken,
    approval: Option<Arc<Approval>>,
    preparation_started: bool,
    retained: Option<FileState>,
    released: bool,
}
impl ReceiveReservation<'_> {
    pub fn token(&self) -> CancellationToken {
        self.cancel.clone()
    }
    pub fn preparing(&mut self) {
        self.preparation_started = true;
    }
    pub fn completed_receipt(&self) -> Option<FileReceipt> {
        self.tasks
            .status_for(&self.id)
            .filter(|task| task.state == FileState::Complete)
            .and_then(|task| task.receipt)
    }
    /// Hand off the exclusive owner only when storage may be opened. An interrupted
    /// resume releases it under the same lock as stop(); rejection keeps it across
    /// asynchronous storage cleanup.
    async fn begin_preparation<F: Future<Output = ()>>(
        mut self,
        connection: &impl FileTransport,
        reject: impl FnOnce(FileError) -> F,
    ) -> Result<Self, Reply> {
        let approval = self.approval_result(connection).await;
        let (cleanup, reply) = {
            let mut entries = self.tasks.0.lock().unwrap();
            let entry = entries
                .iter_mut()
                .find(|e| e.status.id == self.id)
                .expect("reserved receive cannot be evicted");
            if entry.status.state == FileState::Complete
                && let Some(receipt) = &entry.status.receipt
            {
                return Err(Reply::Saved {
                    receipt: receipt.clone(),
                });
            }
            if entry.cancel.is_cancelled() {
                let reason = entry.status.error.unwrap_or(FileError::Cancelled);
                (reason, approval.err().unwrap_or(reason))
            } else if let Err(reason) = approval {
                if reason == FileError::Interrupted
                    && let Some(previous) = self.retained
                {
                    if !entry.status.state.terminal() {
                        entry.status.state = previous;
                    }
                    entry.receive_owner = false;
                    self.tasks.1.publish();
                    self.released = true;
                    return Err(Reply::Failed { reason });
                }
                (reason, reason)
            } else {
                entry.status.state = FileState::Preparing;
                entry.touched = Instant::now();
                self.preparation_started = true;
                self.tasks.1.publish();
                drop(entries);
                return Ok(self);
            }
        };
        reject(cleanup).await;
        Err(Reply::Failed { reason: reply })
    }

    pub async fn wait_for_approval(&self, connection: &Connection) -> Result<(), FileError> {
        self.await_approval(connection).await
    }

    pub async fn await_approval(&self, connection: &impl FileTransport) -> Result<(), FileError> {
        let result = self.approval_result(connection).await;
        if self.approval.is_some() && result.is_ok() {
            self.tasks.update(&self.id, |task| {
                if task.state != FileState::Complete {
                    task.state = FileState::Preparing;
                }
            });
        }
        // The platform still owns this reservation and any retained partial.
        // It joins cleanup before an approval error becomes terminal.
        result
    }
    async fn approval_result(&self, connection: &impl FileTransport) -> Result<(), FileError> {
        let Some(approval) = self.approval.as_ref() else {
            return Ok(());
        };
        n0_future::time::timeout(std::time::Duration::from_secs(60), async {
            let decision = approval.ready.cancelled().fuse();
            let cancelled = self.cancel.cancelled().fuse();
            let closed = connection.closed().fuse();
            futures_util::pin_mut!(decision, cancelled, closed);
            futures_util::select_biased! {
                _ = cancelled => Err(self.tasks.stop_reason(&self.id)),
                _ = closed => Err(connection.peer_error().unwrap_or(FileError::Interrupted)),
                _ = decision => if *approval.decision.lock().unwrap() == Some(true) { Ok(()) } else { Err(FileError::Rejected) },
            }
        }).await.unwrap_or(Err(FileError::Interrupted))
    }
}
impl Drop for ReceiveReservation<'_> {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        let mut entries = self.tasks.0.lock().unwrap();
        let Some(entry) = entries.iter_mut().find(|e| e.status.id == self.id) else {
            return;
        };
        entry.receive_owner = false;
        self.tasks.1.publish();
        // These states have not handed a retained partial to the resume path.
        // Platform preparation errors call fail only after storage cleanup.
        if !self.preparation_started
            && !entry.status.state.terminal()
            && let Some(retained) = self.retained
        {
            if !entry.cancel.is_cancelled() {
                entry.status.state = retained;
            }
        } else if !self.preparation_started && !entry.status.state.terminal() {
            let reason = if entry.cancel.is_cancelled() {
                entry.status.error.unwrap_or(FileError::Cancelled)
            } else {
                FileError::Interrupted
            };
            entry.status.state = if reason == FileError::Cancelled {
                FileState::Cancelled
            } else {
                FileState::Failed
            };
            entry.status.error = Some(reason);
            entry.connection = None;
        }
    }
}

pub struct TaskRemoval<'a> {
    tasks: &'a FileTasks,
    id: String,
}

impl TaskRemoval<'_> {
    pub fn finish(self) {
        self.tasks
            .0
            .lock()
            .unwrap()
            .retain(|entry| entry.status.id != self.id);
        self.tasks.1.publish();
    }
}

impl Drop for TaskRemoval<'_> {
    fn drop(&mut self) {
        if let Some(entry) = self
            .tasks
            .0
            .lock()
            .unwrap()
            .iter_mut()
            .find(|entry| entry.status.id == self.id)
        {
            entry.removing = false;
            self.tasks.1.publish();
        }
    }
}

impl FileTasks {
    /// Capture before the initial snapshot; wait for changes using that revision.
    /// This observes task mutations, not independent path telemetry.
    pub fn revision(&self) -> u64 {
        *self.1.changes.borrow()
    }

    pub async fn changed_since(&self, revision: u64) -> u64 {
        let mut changes = self.1.changes.subscribe();
        let value = changes
            .wait_for(|&v| v != revision)
            .await
            .expect("live task owner");
        *value
    }

    pub fn receipt_revision(&self) -> u64 {
        *self.1.receipts.borrow()
    }

    pub async fn receipt_changed_since(&self, revision: u64) -> u64 {
        let mut changes = self.1.receipts.subscribe();
        let value = changes
            .wait_for(|&v| v != revision)
            .await
            .expect("live task owner");
        *value
    }

    pub fn received_files(&self) -> Vec<FileTaskStatus> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|e| {
                e.status.direction == "receive"
                    && !e.status.directory
                    && e.status.state == FileState::Complete
                    && e.status.receipt.is_some()
            })
            .map(|e| e.status.clone())
            .collect()
    }

    /// Active identities and grant bindings without path/status projection.
    pub fn active_tasks(&self) -> Vec<(String, String, String, Option<Hash>)> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.status.state.active())
            .map(|e| {
                (
                    e.status.id.clone(),
                    e.status.direction.clone(),
                    e.status.peer.clone(),
                    e.guest_grant,
                )
            })
            .collect()
    }

    /// Excludes paused durable items. Recheck expired(id) before cleanup.
    pub fn interrupted_deadlines(&self) -> Vec<(String, Instant)> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|e| {
                !e.receive_owner
                    && e.status.direction == "receive"
                    && e.status.state == FileState::Interrupted
            })
            .map(|e| (e.status.id.clone(), e.touched + Duration::from_secs(60)))
            .collect()
    }

    pub fn begin_removal(
        &self,
        id: &str,
        peer: Option<&str>,
        receive: bool,
    ) -> Result<TaskRemoval<'_>, FileError> {
        self.reserve_removal(id, receive, |entry| {
            peer.is_none_or(|peer| entry.status.peer == peer)
        })
    }

    pub fn begin_receive_removal(
        &self,
        id: &str,
        original: Option<&TaskIdentity>,
    ) -> Result<TaskRemoval<'_>, FileError> {
        self.reserve_removal(id, true, |entry| {
            original.is_none_or(|task| {
                entry.offer.as_ref() == Some(&task.offer)
                    && entry.status.peer == task.peer
                    && entry.guest_grant == task.guest_grant
            })
        })
    }

    fn reserve_removal(
        &self,
        id: &str,
        receive: bool,
        matches: impl Fn(&Entry) -> bool,
    ) -> Result<TaskRemoval<'_>, FileError> {
        let mut entries = self.0.lock().unwrap();
        let direction = if receive { "receive" } else { "send" };
        let entry = entries
            .iter_mut()
            .find(|entry| {
                entry.status.id == id && entry.status.direction == direction && matches(entry)
            })
            .ok_or(FileError::UnknownTask)?;
        if !entry.status.removable() || entry.receive_owner || entry.removing {
            return Err(FileError::Busy);
        }
        entry.removing = true;
        self.1.publish();
        Ok(TaskRemoval {
            tasks: self,
            id: id.to_owned(),
        })
    }

    pub fn retained_actions(&self, id: &str) -> Vec<RetainedAction> {
        let entries = self.0.lock().unwrap();
        let Some(entry) = entries.iter().find(|e| e.status.id == id) else {
            return Vec::new();
        };
        let status = &entry.status;
        if entry.receive_owner || entry.removing || !status.removable() {
            return Vec::new();
        }
        if status.direction == "receive" {
            return vec![RetainedAction::ClearPartial];
        }
        let mut actions = Vec::new();
        if status.retain_source() && status.state == FileState::Paused {
            actions.push(RetainedAction::Resume);
        }
        if status.can_check_saved && status.retain_source() {
            actions.push(RetainedAction::CheckSaved);
        }
        actions.push(RetainedAction::Abandon);
        actions
    }

    pub fn paused_receives(&self) -> Vec<TaskIdentity> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|entry| {
                entry.status.direction == "receive"
                    && entry.status.state == FileState::Paused
                    && !entry.receive_owner
                    && !entry.removing
            })
            .filter_map(|entry| entry.offer.as_ref().map(|offer| entry.identity(offer)))
            .collect()
    }

    /// Construct before restoring healthy records. Keys come from the storage
    /// index, never the untrusted body. A repaired journal rebuilds this set.
    pub fn with_quarantined_sends(ids: impl IntoIterator<Item = String>) -> Self {
        let mut tasks = Self::default();
        tasks.1.quarantined = ids.into_iter().collect();
        tasks
    }

    pub fn retains_send(&self, id: &str, peer: &str, guest_grant: Option<Hash>) -> Option<bool> {
        let entries = self.0.lock().unwrap();
        if self.1.quarantined.contains(id) {
            return None;
        }
        match entries.iter().find(|entry| entry.status.id == id) {
            Some(entry)
                if entry.status.peer == peer
                    && entry.status.direction == "send"
                    && entry.guest_grant == guest_grant =>
            {
                Some(true)
            }
            // A different invitation proves neither absence nor authority.
            Some(_) => None,
            None => Some(false),
        }
    }

    pub fn guest_grant(&self, id: &str) -> Option<Hash> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .find(|entry| entry.status.id == id)?
            .guest_grant
    }

    pub fn send_scope(&self, id: &str) -> FileScope {
        let entries = self.0.lock().unwrap();
        entries
            .iter()
            .find(|entry| entry.status.id == id && entry.status.attempts > 0)
            .map_or(FileScope::New, |entry| {
                FileScope::Original(entry.guest_grant)
            })
    }

    fn bind_send_scope(&self, id: &str, grant: Option<Hash>) {
        if let Some(entry) = self
            .0
            .lock()
            .unwrap()
            .iter_mut()
            .find(|entry| entry.status.id == id)
        {
            entry.guest_grant = grant;
            self.1.publish();
        }
    }

    pub(crate) fn durable_identity(&self, offer: &FileOffer) -> Result<TaskIdentity, FileError> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .find(|entry| entry.status.id == offer.id)
            .map(|entry| entry.identity(offer))
            .ok_or(FileError::UnknownTask)
    }

    pub(crate) fn send_checkpoint(
        &self,
        offer: &FileOffer,
        commit_possible: bool,
    ) -> Result<SendCheckpoint, FileError> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .find(|entry| entry.status.id == offer.id)
            .map(|entry| entry.send_checkpoint(offer, commit_possible))
            .ok_or(FileError::UnknownTask)
    }

    /// Persist the negative resume verdict even when lookup skipped upload.
    pub fn restart_checkpoint(&self, offer: &FileOffer) -> Result<SendCheckpoint, FileError> {
        let checkpoint = self.send_checkpoint(offer, false)?;
        if !checkpoint.restart_required {
            return Err(FileError::Busy);
        }
        Ok(checkpoint)
    }

    /// Both upload and explicit lookup end here. Keep the active task slot
    /// until finish_with publishes the result (and any share snapshot) once.
    /// Only a protocol verdict can change that result, never journal I/O.
    pub async fn after_send(
        &self,
        offer: &FileOffer,
        closing: bool,
        durable: bool,
        commit_possible: bool,
        result: &mut Result<FileReceipt, FileError>,
        journal: &impl ReceiptJournal,
    ) -> Result<AfterSend, FileError> {
        if let Ok(receipt) = result {
            match checked_receipt(offer, receipt.clone()) {
                Ok(receipt) => {
                    let checkpoint = self.send_checkpoint(offer, true)?;
                    let sent = SettledSend {
                        identity: checkpoint.identity,
                        resumed: checkpoint.resumed,
                        receipt,
                    };
                    if let Err(error) = journal.persist(&sent).await {
                        // Leave the last durable checkpoint available for explicit lookup.
                        journal.diagnostic(&offer.id, "persist receipt", error);
                    } else if let Err(error) = journal.prune(&sent).await {
                        journal.diagnostic(&offer.id, "prune checkpoint", error);
                    }
                    return Ok(AfterSend::Done);
                }
                Err(_) => {
                    // A mismatched lookup must not consume or rewrite the original checkpoint.
                    *result = Err(FileError::ResultUnconfirmed);
                    return Ok(AfterSend::Keep(None));
                }
            }
        }
        if closing && durable && *result == Err(FileError::Interrupted) {
            *result = Err(FileError::Paused);
        }
        if *result == Err(FileError::Paused)
            || durable && commit_possible && *result == Err(FileError::ResultUnconfirmed)
        {
            let mut entries = self.0.lock().unwrap();
            let entry = entries
                .iter_mut()
                .find(|e| e.status.id == offer.id)
                .ok_or(FileError::UnknownTask)?;
            entry.retained_send = true;
            let checkpoint = durable.then(|| entry.send_checkpoint(offer, commit_possible));
            entry.status.can_check_saved = checkpoint.as_ref().is_some_and(|c| c.commit_possible);
            self.1.publish();
            return Ok(if entry.status.error == Some(FileError::RestartRequired) {
                AfterSend::RestartRequired(checkpoint)
            } else {
                AfterSend::Keep(checkpoint)
            });
        }
        Ok(if durable {
            AfterSend::Remove
        } else {
            AfterSend::Done
        })
    }

    pub fn restore<S, P, F>(
        &self,
        record: &TaskRecord<S, P, F>,
        local_path: Option<PathBuf>,
        source_required: bool,
    ) -> Result<(), FileError> {
        let identity = record.identity();
        let offer = &identity.offer;
        let send = matches!(record, TaskRecord::Send { .. } | TaskRecord::Sent(_));
        let mut status = FileTaskStatus::new(
            offer.id.clone(),
            if send { "send" } else { "receive" },
            identity.peer.clone(),
            offer.name.clone(),
            offer.size,
        );
        status.directory = offer.tree_entries.is_some();
        status.attempts = identity.attempts;
        status.state = FileState::Paused;
        status.local_path = local_path;
        match record {
            TaskRecord::Send { checkpoint, .. } => {
                status.bytes = checkpoint.bytes;
                status.resumed_bytes = checkpoint.resumed;
                status.can_check_saved = checkpoint.commit_possible;
                status.error = if checkpoint.restart_required {
                    Some(FileError::RestartRequired)
                } else if checkpoint.commit_possible {
                    status.state = FileState::ResultUnconfirmed;
                    Some(FileError::ResultUnconfirmed)
                } else {
                    source_required.then_some(FileError::SourceFailed)
                };
            }
            TaskRecord::Sent(sent) => {
                status.bytes = sent.receipt.size;
                status.resumed_bytes = sent.resumed;
                status.state = FileState::Complete;
                status.receipt = Some(sent.receipt.clone());
            }
            TaskRecord::Receive { checkpoint, .. } => status.bytes = checkpoint.offset,
            TaskRecord::Saved { receipt, .. } => {
                status.bytes = receipt.size;
                status.state = FileState::Complete;
                status.receipt = Some(receipt.clone());
            }
            TaskRecord::Cleared {
                staging: Some((checkpoint, _)),
                ..
            } => {
                status.bytes = checkpoint.offset;
                status.error = Some(FileError::SaveFailed);
            }
            TaskRecord::Publishing { .. } | TaskRecord::Cleared { staging: None, .. } => {
                return Err(FileError::SaveFailed);
            }
        }
        let mut entries = self.0.lock().unwrap();
        Self::insert(
            &mut entries,
            status,
            (!send).then(|| offer.clone()),
            None,
            false,
        )?;
        let entry = entries.back_mut().expect("restored task");
        entry.retained_send = matches!(record, TaskRecord::Send { .. });
        entry.guest_grant = identity.guest_grant;
        self.1.settled(&entry.status);
        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[cfg(feature = "nat-lab-test-hooks")]
    pub fn drop_next_reply(&self, name: String, reply: TestReply) {
        *self.2.lock().unwrap() = Some((name, reply));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[cfg(feature = "nat-lab-test-hooks")]
    fn take_dropped_reply(&self, offer: &FileOffer, at: TestReply) -> Option<TestReply> {
        let mut fault = self.2.lock().unwrap();
        let applies = fault.as_ref().is_some_and(|(name, reply)| {
            offer.name == *name
                && (*reply == at || (*reply == TestReply::HoldSaved && at == TestReply::Saved))
        });
        if applies {
            fault.take().map(|(_, reply)| reply)
        } else {
            None
        }
    }

    #[cfg(all(feature = "nat-lab-test-hooks", not(target_arch = "wasm32")))]
    pub fn test_cut_after(&self, name: String, after: u64, permanent: bool) {
        *self.3.lock().unwrap() = Some(TransferCut {
            name,
            after,
            permanent,
        });
    }

    #[cfg(all(feature = "nat-lab-test-hooks", not(target_arch = "wasm32")))]
    fn take_transfer_cut(&self, id: &str, bytes: u64) -> Option<bool> {
        let mut cut = self.3.lock().unwrap();
        if cut.as_ref().is_some_and(|c| {
            bytes >= c.after && self.status_for(id).is_some_and(|s| s.name == c.name)
        }) {
            cut.take().map(|c| c.permanent)
        } else {
            None
        }
    }

    /// Wait without holding a group lock. Recheck cancellation and call
    /// begin under the group lock: another owner may have won this slot.
    pub async fn wait_for_slot(&self, id: &str) {
        loop {
            let revision = self.revision();
            if Self::insertion_slot(&self.0.lock().unwrap(), id).is_ok() {
                return;
            }
            self.changed_since(revision).await;
        }
    }

    pub fn begin(&self, status: FileTaskStatus) -> Result<CancellationToken, FileError> {
        let mut entries = self.0.lock().unwrap();
        let cancel = Self::insert(&mut entries, status, None, None, false)?;
        self.1.publish();
        Ok(cancel)
    }

    pub fn begin_send_attempt(
        &self,
        status: FileTaskStatus,
    ) -> Result<(CancellationToken, SendAttempt), FileError> {
        if status.direction != "send" || status.state != FileState::Preparing {
            return Err(FileError::InvalidFile);
        }
        let mut entries = self.0.lock().unwrap();
        let cancel = Self::insert(&mut entries, status, None, None, false)?;
        let attempt = entries.back_mut().expect("inserted send").bind_attempt();
        self.1.publish();
        Ok((cancel, attempt))
    }

    pub fn attempt_status(&self, attempt: &SendAttempt) -> Option<FileTaskStatus> {
        let entries = self.0.lock().unwrap();
        attempt
            .settled
            .get()
            .cloned()
            .or_else(|| entries.iter().find(|e| e.owns(attempt)).map(Self::snapshot))
    }

    pub fn cancel_attempt(&self, attempt: &SendAttempt) -> bool {
        let mut entries = self.0.lock().unwrap();
        let Some(entry) = entries.iter_mut().find(|e| e.owns(attempt)) else {
            return false;
        };
        self.stop_entry(entry, FileError::Cancelled) != FileStop::Unchanged
    }

    pub async fn check_saved_before_resume<T, Open>(
        &self,
        offer: &FileOffer,
        budget: Duration,
        commit_possible: bool,
        check_only: bool,
        cancel: &CancellationToken,
        mut open: impl FnMut(Instant) -> Open,
    ) -> ContinueFrom
    where
        Open: Future<Output = Result<(SendStream<T>, FileStream), FileError>>,
    {
        self.update(&offer.id, |status| {
            if status.state == FileState::Preparing {
                status.state = FileState::CheckingResult;
            }
        });
        let outcome = tokio::select! { biased;
            _ = cancel.cancelled() => Err(self.stop_reason(&offer.id)),
            outcome = lookup_result(&mut open, offer, Instant::now() + budget) => Ok(outcome),
        };
        let next = after_result_check(outcome, commit_possible, check_only);
        if next == ContinueFrom::RestartRequired {
            self.update(&offer.id, |status| {
                status.error = Some(FileError::RestartRequired);
                status.can_check_saved = false;
            });
        }
        next
    }

    pub fn begin_resume(&self, id: &str) -> Result<CancellationToken, FileError> {
        self.begin_resume_attempt(id).map(|(cancel, _)| cancel)
    }

    pub fn begin_resume_attempt(
        &self,
        id: &str,
    ) -> Result<(CancellationToken, SendAttempt), FileError> {
        let mut entries = self.0.lock().unwrap();
        if entries
            .iter()
            .filter(|entry| entry.status.state.active())
            .count()
            >= ACTIVE_TASKS
        {
            return Err(FileError::Busy);
        }
        let entry = entries
            .iter_mut()
            .find(|entry| entry.status.id == id && entry.status.direction == "send")
            .ok_or(FileError::UnknownTask)?;
        if !matches!(
            entry.status.state,
            FileState::Paused | FileState::ResultUnconfirmed
        ) || entry.removing
        {
            return Err(FileError::Busy);
        }
        if entry.status.error == Some(FileError::RestartRequired) {
            return Err(FileError::RestartRequired);
        }
        entry.cancel = CancellationToken::new();
        entry.status.state = FileState::Preparing;
        entry.status.error = None;
        entry.touched = Instant::now();
        self.1.publish();
        Ok((entry.cancel.clone(), entry.bind_attempt()))
    }

    fn insertion_slot(entries: &VecDeque<Entry>, id: &str) -> Result<Option<usize>, FileError> {
        if entries.iter().any(|entry| entry.status.id == id)
            || entries
                .iter()
                .filter(|entry| entry.status.state.active())
                .count()
                >= ACTIVE_TASKS
        {
            return Err(FileError::Busy);
        }
        if entries.len() < TASK_HISTORY {
            return Ok(None);
        }
        entries
            .iter()
            .position(|entry| {
                entry.status.state.terminal()
                    && !entry.receive_owner
                    && !entry.removing
                    && !entry.retained_send
            })
            .map(Some)
            .ok_or(FileError::Busy)
    }

    fn insert(
        entries: &mut VecDeque<Entry>,
        status: FileTaskStatus,
        offer: Option<FileOffer>,
        approval: Option<Arc<Approval>>,
        receive_owner: bool,
    ) -> Result<CancellationToken, FileError> {
        if let Some(index) = Self::insertion_slot(entries, &status.id)? {
            entries.remove(index);
        }
        let cancel = CancellationToken::new();
        entries.push_back(Entry {
            status,
            attempt: None,
            cancel: cancel.clone(),
            connection: None,
            touched: n0_future::time::Instant::now(),
            approval,
            offer,
            receive_owner,
            removing: false,
            retained_send: false,
            guest_grant: None,
        });
        Ok(cancel)
    }

    /// A guest request reserves the same bounded task slot as an ordinary
    /// receive, but no platform file is created before explicit approval.
    pub fn begin_guest_receive(
        &self,
        offer: &FileOffer,
        peer: &str,
    ) -> Result<ReceiveReservation<'_>, FileError> {
        self.reserve_receive(offer, peer, true, ReceiveMode::Direct, None)
    }

    fn reserve_receive(
        &self,
        offer: &FileOffer,
        peer: &str,
        require_approval: bool,
        mode: ReceiveMode,
        guest_grant: Option<Hash>,
    ) -> Result<ReceiveReservation<'_>, FileError> {
        offer.validate()?;
        let mut entries = self.0.lock().unwrap();
        let fresh = !entries.iter().any(|entry| entry.status.id == offer.id);
        if fresh {
            if mode == ReceiveMode::Retained {
                return Err(FileError::UnknownTask);
            }
            let mut status = FileTaskStatus::new(
                offer.id.clone(),
                "receive",
                peer.into(),
                offer.name.clone(),
                offer.size,
            );
            status.directory = offer.tree_entries.is_some();
            let approval = require_approval.then(|| {
                Arc::new(Approval {
                    decision: Mutex::new(None),
                    ready: CancellationToken::new(),
                })
            });
            if require_approval {
                status.state = FileState::AwaitingApproval;
            }
            // Publish the bounded entry and its owner in the same critical
            // section; cancellation can never observe an unowned reservation.
            Self::insert(&mut entries, status, Some(offer.clone()), approval, true)?;
            entries.back_mut().expect("inserted receive").guest_grant = guest_grant;
        }
        {
            let at_capacity = !fresh
                && entries
                    .iter()
                    .filter(|entry| entry.status.state.active())
                    .count()
                    >= ACTIVE_TASKS;
            let entry = entries
                .iter_mut()
                .find(|e| e.status.id == offer.id)
                .ok_or(FileError::UnknownTask)?;
            let previous = entry.status.state;
            if !fresh {
                if entry.status.peer != peer
                    || entry.status.direction != "receive"
                    || entry.offer.as_ref() != Some(offer)
                    || entry.guest_grant != guest_grant
                {
                    return Err(if mode == ReceiveMode::Direct {
                        FileError::Busy
                    } else {
                        FileError::Rejected
                    });
                }
                if mode == ReceiveMode::Offer || entry.receive_owner || entry.removing {
                    return Err(FileError::Busy);
                }
                if entry.cancel.is_cancelled()
                    || !matches!(
                        entry.status.state,
                        FileState::Interrupted | FileState::Paused | FileState::Complete
                    )
                {
                    return Err(if mode == ReceiveMode::Direct {
                        FileError::Busy
                    } else {
                        FileError::UnknownTask
                    });
                }
                if entry.status.state == FileState::Paused {
                    if at_capacity {
                        return Err(FileError::Busy);
                    }
                    entry.status.state = FileState::Preparing;
                }
            }
            entry.offer = Some(offer.clone());
            entry.receive_owner = true;
            self.1.publish();
            entry.touched = n0_future::time::Instant::now();
            if !fresh && previous == FileState::Complete {
                return Ok(ReceiveReservation {
                    tasks: self,
                    id: offer.id.clone(),
                    cancel: entry.cancel.clone(),
                    approval: None,
                    preparation_started: false,
                    retained: Some(previous),
                    released: false,
                });
            }
            if require_approval
                && (entry.approval.is_none() || !fresh && mode == ReceiveMode::Retained)
            {
                entry.approval = Some(Arc::new(Approval {
                    decision: Mutex::new(None),
                    ready: CancellationToken::new(),
                }));
            }
            if entry
                .approval
                .as_ref()
                .is_some_and(|a| a.decision.lock().unwrap().is_none())
            {
                entry.status.state = FileState::AwaitingApproval;
            }
            Ok(ReceiveReservation {
                tasks: self,
                id: offer.id.clone(),
                cancel: entry.cancel.clone(),
                approval: entry.approval.clone(),
                preparation_started: false,
                retained: (!fresh).then_some(previous),
                released: false,
            })
        }
    }
    pub fn decide_file(&self, id: &str, approve: bool) -> Result<bool, FileError> {
        let entries = self.0.lock().unwrap();
        let entry = entries
            .iter()
            .find(|e| e.status.id == id)
            .ok_or(FileError::UnknownTask)?;
        let approval = entry.approval.as_ref().ok_or(FileError::Rejected)?;
        if entry.status.state != FileState::AwaitingApproval || entry.cancel.is_cancelled() {
            return Ok(false);
        }
        let mut decision = approval.decision.lock().unwrap();
        if decision.is_some() {
            return Ok(false);
        }
        *decision = Some(approve);
        approval.ready.cancel();
        Ok(true)
    }
    pub fn begin_receive(
        &self,
        offer: &FileOffer,
        peer: &str,
    ) -> Result<ReceiveReservation<'_>, FileError> {
        self.reserve_receive(offer, peer, false, ReceiveMode::Direct, None)
    }

    fn saved_result(
        &self,
        offer: &FileOffer,
        peer: &str,
        guest_grant: Option<Hash>,
        identity: TaskIdentity,
        receipt: FileReceipt,
    ) -> ReceiveResult {
        if identity.attempts == 0
            || identity.peer != peer
            || identity.guest_grant != guest_grant
            || identity.offer != *offer
        {
            return ReceiveResult::Unknown;
        }
        let Ok(receipt) = checked_receipt(offer, receipt) else {
            return ReceiveResult::Unknown;
        };
        let entries = self.0.lock().unwrap();
        if let Some(entry) = entries.iter().find(|e| e.status.id == offer.id) {
            if entry.status.direction != "receive"
                || entry.status.peer != peer
                || entry.offer.as_ref() != Some(offer)
                || entry.guest_grant != guest_grant
            {
                return ReceiveResult::Unknown;
            }
            if entry.removing || entry.receive_owner || entry.status.state.active() {
                return ReceiveResult::Pending;
            }
            if entry.status.state != FileState::Complete
                || entry.status.receipt.as_ref() != Some(&receipt)
            {
                return ReceiveResult::Unknown;
            }
        }
        ReceiveResult::Saved { receipt }
    }

    /// This is a read-only, scoped lookup: a missing, evicted or different
    /// identity does not reserve a slot, prompt a guest, or open a sink.
    pub(crate) fn receive_result(
        &self,
        offer: &FileOffer,
        peer: &str,
        guest_grant: Option<Hash>,
    ) -> ReceiveResult {
        let entries = self.0.lock().unwrap();
        let Some(entry) = entries.iter().find(|entry| {
            entry.status.direction == "receive"
                && entry.status.peer == peer
                && entry.offer.as_ref() == Some(offer)
                && entry.guest_grant == guest_grant
        }) else {
            return ReceiveResult::Unknown;
        };
        if entry.removing {
            return ReceiveResult::Pending;
        }
        match &entry.status {
            FileTaskStatus {
                receipt: Some(receipt),
                state: FileState::Complete,
                ..
            } => ReceiveResult::Saved {
                receipt: receipt.clone(),
            },
            FileTaskStatus {
                error: Some(reason),
                state: FileState::Failed | FileState::Cancelled,
                ..
            } => ReceiveResult::Failed { reason: *reason },
            FileTaskStatus {
                state: FileState::Interrupted | FileState::Paused,
                ..
            } if !entry.receive_owner => ReceiveResult::Resumable,
            _ => ReceiveResult::Pending,
        }
    }

    pub fn update(&self, id: &str, update: impl FnOnce(&mut FileTaskStatus)) {
        if let Some(entry) = self
            .0
            .lock()
            .unwrap()
            .iter_mut()
            .find(|entry| entry.status.id == id)
        {
            update(&mut entry.status);
            self.1.publish();
            entry.touched = n0_future::time::Instant::now();
        }
    }

    pub fn connection(&self, id: &str, connection: Option<&Connection>) {
        self.transport(id, connection);
    }

    pub(crate) fn clear_transport(&self, id: &str) {
        self.connection(id, None);
    }

    pub(crate) fn transport(&self, id: &str, connection: Option<&impl FileTransport>) {
        if let Some(entry) = self
            .0
            .lock()
            .unwrap()
            .iter_mut()
            .find(|entry| entry.status.id == id)
        {
            self.1.publish();
            if connection.is_none()
                && let Some(previous) = &entry.connection
            {
                entry.status.transport = Some((previous.status)());
            }
            entry.connection = connection.cloned().map(|transport| {
                let observed = transport.clone();
                let fault = transport.clone();
                FileActivity {
                    abort: Box::new(move |code, reason| transport.abort(code, reason)),
                    status: Box::new(move || observed.status()),
                    cut: Box::new(move |permanent| fault.cut_carrier(permanent)),
                }
            });
            if let Some(connection) = connection {
                entry.status.attempts = entry.status.attempts.saturating_add(1);
                entry.status.transport = Some(connection.status());
            }
        }
    }

    fn snapshot(entry: &Entry) -> FileTaskStatus {
        let mut status = entry.status.clone();
        if let Some(activity) = &entry.connection {
            status.transport = Some((activity.status)());
        }
        status
    }

    pub fn status(&self) -> Vec<FileTaskStatus> {
        self.0.lock().unwrap().iter().map(Self::snapshot).collect()
    }

    pub fn status_for(&self, id: &str) -> Option<FileTaskStatus> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .find(|entry| entry.status.id == id)
            .map(Self::snapshot)
    }

    pub fn token(&self, id: &str) -> Option<CancellationToken> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .find(|entry| entry.status.id == id)
            .map(|entry| entry.cancel.clone())
    }

    pub fn finish(&self, id: &str, result: &Result<FileReceipt, FileError>) {
        self.finish_with(id, result, |_| ());
    }

    pub fn finish_with<T>(
        &self,
        id: &str,
        result: &Result<FileReceipt, FileError>,
        collect: impl FnOnce(&FileTaskStatus) -> T,
    ) -> Option<T> {
        let mut entries = self.0.lock().unwrap();
        let entry = entries.iter_mut().find(|entry| entry.status.id == id)?;
        Self::finish_entry(entry, result);
        self.1.settled(&entry.status);
        Some(collect(&entry.status))
    }

    fn finish_entry(entry: &mut Entry, result: &Result<FileReceipt, FileError>) {
        let status = &mut entry.status;
        if !matches!(
            result,
            Err(FileError::Paused | FileError::ResultUnconfirmed)
        ) {
            entry.retained_send = false;
            status.can_check_saved = false;
        }
        match result {
            Ok(receipt) => {
                status.state = FileState::Complete;
                status.bytes = receipt.size;
                status.receipt = Some(receipt.clone());
                status.error = None;
            }
            Err(error) => {
                status.state = match error {
                    FileError::Cancelled => FileState::Cancelled,
                    FileError::NotSent => FileState::NotSent,
                    FileError::ResultUnconfirmed => {
                        status.can_check_saved = entry.retained_send;
                        FileState::ResultUnconfirmed
                    }
                    FileError::Paused => FileState::Paused,
                    _ => FileState::Failed,
                };
                if *error != FileError::Paused
                    && (*error != FileError::NotSent || status.error.is_none())
                {
                    status.error = Some(*error);
                }
            }
        }
        entry.connection = None;
        entry.touched = n0_future::time::Instant::now();
        if let Some(attempt) = entry.attempt.take() {
            let _ = attempt.settled.set(status.clone());
        }
    }

    fn finish_receive(
        &self,
        offer: &FileOffer,
        peer: &str,
        local_path: Option<&Path>,
        result: &Result<FileReceipt, FileError>,
    ) {
        let mut entries = self.0.lock().unwrap();
        let entry = entries
            .iter_mut()
            .find(|entry| entry.status.id == offer.id)
            .filter(|entry| {
                entry.status.direction == "receive"
                    && entry.status.peer == peer
                    && entry.status.name == offer.name
                    && entry.status.size == offer.size
                    && entry.offer.as_ref().is_none_or(|saved| saved == offer)
            });
        if let Some(entry) = entry {
            entry.status.local_path = local_path.map(Path::to_owned);
            Self::finish_entry(entry, result);
            self.1.settled(&entry.status);
        }
    }

    pub fn fail_receive(&self, id: &str, reason: FileError) {
        let mut entries = self.0.lock().unwrap();
        let Some(entry) = entries.iter_mut().find(|entry| entry.status.id == id) else {
            return;
        };
        // Another cleanup owner may already have published SaveFailed, or a
        // committed receipt. A later refusal never overwrites that truth.
        if entry.status.state.terminal() {
            return;
        }
        entry.status.state = if reason == FileError::Cancelled {
            FileState::Cancelled
        } else {
            FileState::Failed
        };
        entry.status.error = Some(reason);
        self.1.publish();
        entry.connection = None;
        entry.touched = n0_future::time::Instant::now();
    }

    pub fn cancel(&self, id: &str) -> Result<bool, FileError> {
        self.stop(id, FileError::Cancelled)
    }

    pub fn stop_reason(&self, id: &str) -> FileError {
        self.status_for(id)
            .and_then(|task| task.error)
            .unwrap_or(FileError::Cancelled)
    }

    /// Stopping the local wait is not evidence that the peer stopped before saving.
    pub fn send_stop_reason(&self, id: &str, commit_possible: bool) -> FileError {
        if commit_possible {
            FileError::ResultUnconfirmed
        } else {
            self.stop_reason(id)
        }
    }

    pub fn stop(&self, id: &str, reason: FileError) -> Result<bool, FileError> {
        Ok(self.stop_for_host(id, reason)? != FileStop::Unchanged)
    }

    pub fn stop_for_host(&self, id: &str, reason: FileError) -> Result<FileStop, FileError> {
        let mut entries = self.0.lock().unwrap();
        let entry = entries
            .iter_mut()
            .find(|entry| entry.status.id == id)
            .ok_or(FileError::UnknownTask)?;
        Ok(self.stop_entry(entry, reason))
    }

    fn stop_entry(&self, entry: &mut Entry, reason: FileError) -> FileStop {
        if entry.status.state.active() && !entry.cancel.is_cancelled() {
            let action = if entry.status.direction == "receive"
                && !(entry.receive_owner && entry.status.state == FileState::AwaitingApproval)
            {
                FileStop::DiscardPartial
            } else {
                FileStop::Signalled
            };
            entry.status.error = Some(reason);
            entry.cancel.cancel();
            if let Some(connection) = &entry.connection {
                (connection.abort)(stop_code(reason), b"file task stopped");
            }
            // Cancellation is a request. The platform owner publishes the
            // terminal state only after its I/O and partial cleanup finish.
            entry.status.state = FileState::Cancelling;
            self.1.publish();
            return action;
        }
        FileStop::Unchanged
    }

    /// Technical host control: interrupt only this task's current transport.
    /// The sender may resume on another stream.
    pub fn disconnect(&self, id: &str) -> Result<(), FileError> {
        self.cut_carrier(id, false)
    }

    pub fn cut_carrier(&self, id: &str, permanent: bool) -> Result<(), FileError> {
        let entries = self.0.lock().unwrap();
        let entry = entries
            .iter()
            .find(|entry| entry.status.id == id)
            .ok_or(FileError::UnknownTask)?;
        let connection = entry.connection.as_ref().ok_or(FileError::Interrupted)?;
        (connection.cut)(permanent);
        Ok(())
    }

    pub fn cancel_all(&self, receives_only: bool) {
        self.stop_all(receives_only, FileError::Cancelled);
    }

    pub fn stop_all(&self, receives_only: bool, reason: FileError) {
        for (id, direction, _, _) in self.active_tasks() {
            if !receives_only || direction == "receive" {
                let _ = self.stop(&id, reason);
            }
        }
    }

    pub fn expired(&self, id: &str) -> bool {
        self.0
            .lock()
            .unwrap()
            .iter()
            .find(|entry| entry.status.id == id)
            .is_none_or(|entry| {
                !entry.receive_owner
                    && entry.status.state == FileState::Interrupted
                    && entry.touched.elapsed().as_secs() >= 60
            })
    }
}

pub fn peer_error(connection: &Connection) -> Option<FileError> {
    let FlowEnd::ApplicationClosed { code, reason } =
        classify_connection_error(&connection.close_reason()?)
    else {
        return None;
    };
    // Older dedicated file peers used code 1 and a textual cause.
    if code == 1 {
        match reason.as_ref() {
            b"file access revoked" | b"browser active network changed" => {
                return Some(FileError::AccessRevoked);
            }
            b"file service disabled"
            | b"browser file service disabled"
            | b"file host closed"
            | b"browser file host closed"
            | b"browser file host dropped" => return Some(FileError::ServiceDisabled),
            b"file receiver busy" => return Some(FileError::Busy),
            b"file rejected" => return Some(FileError::Rejected),
            _ => {}
        }
    }
    stop_error(code)
}

pub fn peer_cancelled(connection: &Connection) -> bool {
    peer_error(connection) == Some(FileError::Cancelled)
}

/// A lost connection may still leave an already received file saving locally.
/// Only the explicit per-file cancellation code interrupts that save owner.
pub async fn cancelled_by_peer(connection: &Connection) {
    connection.closed().await;
    if !peer_cancelled(connection) {
        futures_util::future::pending::<()>().await;
    }
}

pub fn path_status(connection: &Connection) -> serde_json::Value {
    serde_json::json!({"peer":connection.remote_id().to_string(), "connection":connection.stable_id(),
        "paths":connection.paths().iter().map(|path| serde_json::json!({"id":path.id().to_string(),"remote":path.remote_addr(),
            "selected":path.is_selected(),"tx_bytes":path.stats().udp_tx.bytes,
            "rx_bytes":path.stats().udp_rx.bytes,
            "tx_datagrams":path.stats().udp_tx.datagrams,
            "rx_datagrams":path.stats().udp_rx.datagrams,
            "cwnd_bytes":path.stats().cwnd,"in_flight_bytes":path.stats().bytes_in_flight,"pto_count":path.stats().pto_count,
            "probe_timeout_us":path.stats().probe_timeout.as_micros(),
            "lost_packets":path.stats().lost_packets,"congestion_events":path.stats().congestion_events,
            "tx_data_blocked":path.stats().frame_tx.data_blocked,
            "rx_data_blocked":path.stats().frame_rx.data_blocked,
            "tx_stream_data_blocked":path.stats().frame_tx.stream_data_blocked,
            "rx_stream_data_blocked":path.stats().frame_rx.stream_data_blocked,
            "rtt_us":path.stats().rtt.as_micros()})).collect::<Vec<_>>()})
}

#[cfg(test)]
mod storage_tests {
    use super::*;
    use std::{io::Write, path::PathBuf};

    #[tokio::test]
    async fn upload_boundary_rejects_growth_and_a_different_version_at_eof() {
        use std::{
            fs,
            time::{Duration, UNIX_EPOCH},
        };
        use tokio::io::AsyncSeekExt;

        let directory = Directory::new();
        let path = directory.0.join("upload.txt");
        let timestamp = UNIX_EPOCH + Duration::from_secs(1_750_000_000);
        fs::write(&path, b"one").unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(timestamp)
            .unwrap();
        let mut file = tokio::fs::File::open(&path).await.unwrap();

        for (contents, changed_at, unchanged) in [
            (b"one".as_slice(), timestamp, true),
            // Same timestamp to show that EOF is checked independently.
            (b"longer".as_slice(), timestamp, false),
            (b"two".as_slice(), timestamp + Duration::from_secs(5), false),
        ] {
            fs::write(&path, contents).unwrap();
            fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(changed_at)
                .unwrap();
            file.rewind().await.unwrap();
            let mut pending = [0; 3];
            file.read_exact(&mut pending).await.unwrap();
            let result = verify_upload_source_end(&mut file, async |source| {
                Ok(source.metadata().await?.modified()? == timestamp)
            })
            .await;
            assert_eq!(result.is_ok(), unchanged);
        }

        fs::write(&path, b"").unwrap();
        file.rewind().await.unwrap();
        verify_upload_source_end(&mut file, async |_| Ok(true))
            .await
            .unwrap();
        fs::write(&path, b"added").unwrap();
        assert!(
            verify_upload_source_end(&mut file, async |_| Ok(true))
                .await
                .is_err()
        );
    }

    #[test]
    fn tree_path_visits_only_the_chosen_chain_at_the_depth_and_entry_limits() {
        let depth = usize::from(MAX_TREE_DEPTH);
        let mut manifest = (0..depth)
            .map(|parent| (parent, "dir", true))
            .collect::<Vec<_>>();
        manifest.resize(MAX_TREE_ENTRIES as usize, (depth, "leaf", false));
        let calls = std::cell::Cell::new(0);
        let path = tree_relative_path(&manifest, MAX_TREE_ENTRIES, |&(parent, name, dir)| {
            calls.set(calls.get() + 1);
            (parent, name, dir)
        })
        .unwrap();
        assert_eq!(calls.get(), depth + 1);
        assert_eq!(
            path,
            std::iter::repeat_n("dir", depth)
                .chain(["leaf"])
                .collect::<PathBuf>()
        );
        let resolve = |entries: &[(usize, &str, bool)], id| {
            tree_relative_path(entries, id, |&(parent, name, dir)| (parent, name, dir))
        };
        assert_eq!(resolve(&manifest, 0).unwrap(), PathBuf::new());
        assert!(resolve(&manifest, MAX_TREE_ENTRIES + 1).is_err());
        manifest.push((0, "extra", false));
        assert!(resolve(&manifest, 1).is_err());
        manifest.truncate(depth);
        manifest.push((depth, "too-deep", true));
        assert!(resolve(&manifest, depth as u64 + 1).is_err());
        assert!(resolve(&[(0, "file", false), (1, "leaf", false)], 2).is_err());
        assert!(resolve(&[(1, "cycle", true)], 1).is_err());
        assert!(resolve(&[(0, "..", false)], 1).is_err());
    }

    #[tokio::test]
    async fn dedicated_file_connections_decode_previous_and_current_stop_causes() {
        let client = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
            .bind_addr("127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap())
            .unwrap()
            .bind()
            .await
            .unwrap();
        let server = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
            .alpns(vec![FILE_ALPN.to_vec()])
            .bind_addr("127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap())
            .unwrap()
            .bind()
            .await
            .unwrap();
        let address = server.bound_sockets()[0];
        for (code, text, expected) in [
            (1u32, b"file cancelled".as_slice(), FileError::Cancelled),
            (1, b"file access revoked", FileError::AccessRevoked),
            (
                1,
                b"browser file service disabled",
                FileError::ServiceDisabled,
            ),
            (1, b"file receiver busy", FileError::Busy),
            (3, b"file task stopped", FileError::AccessRevoked),
            (4, b"file task stopped", FileError::ServiceDisabled),
            (5, b"file task stopped", FileError::Busy),
            (6, b"file task stopped", FileError::Rejected),
        ] {
            let (outgoing, incoming) = tokio::join!(
                client.connect(
                    iroh::EndpointAddr::new(server.id()).with_ip_addr(address),
                    FILE_ALPN
                ),
                async { server.accept().await.unwrap().await.unwrap() }
            );
            let outgoing = outgoing.unwrap();
            let (wire_code, wire_reason) = legacy_stop(u64::from(code), text);
            assert_eq!(wire_code, 1u32.into());
            incoming.close(wire_code, wire_reason);
            tokio::time::timeout(std::time::Duration::from_secs(3), outgoing.closed())
                .await
                .unwrap();
            assert_eq!(peer_error(&outgoing), Some(expected));
        }
        tokio::join!(client.close(), server.close());
    }

    #[test]
    fn first_stop_cause_survives_later_host_cleanup() {
        for reason in [
            FileError::Cancelled,
            FileError::AccessRevoked,
            FileError::ServiceDisabled,
        ] {
            let tasks = FileTasks::default();
            let token = tasks
                .begin(FileTaskStatus::new(
                    "task".into(),
                    "send",
                    "peer".into(),
                    "file".into(),
                    1,
                ))
                .unwrap();
            assert!(tasks.stop("task", reason).unwrap());
            tasks.stop_all(false, FileError::ServiceDisabled);
            assert!(token.is_cancelled());
            assert_eq!(tasks.stop_reason("task"), reason);
            assert_eq!(stop_error(u64::from(stop_code(reason))), Some(reason));
            tasks.finish("task", &Err(reason));
            let status = tasks.status_for("task").unwrap();
            assert_eq!(status.error, Some(reason));
            assert_eq!(
                status.state,
                if reason == FileError::Cancelled {
                    FileState::Cancelled
                } else {
                    FileState::Failed
                }
            );
        }
    }

    // An owned storage adapter at the FileSink seam. The exceptional case is
    // an ordinary remove_file error on our own directory, not a host hook.
    struct Storage {
        path: PathBuf,
        release: Option<tokio::sync::oneshot::Receiver<()>>,
    }
    impl FileSink for Storage {
        fn write(&mut self, offset: u64, bytes: Vec<u8>) -> FileFuture<'_, ()> {
            Box::pin(async move {
                use std::io::{Seek, SeekFrom};
                let mut file = std::fs::OpenOptions::new()
                    .write(true)
                    .open(&self.path)
                    .map_err(|_| FileError::SaveFailed)?;
                file.seek(SeekFrom::Start(offset))
                    .and_then(|_| file.write_all(&bytes))
                    .map_err(|_| FileError::SaveFailed)
            })
        }
        fn save(&mut self) -> FileFuture<'_, String> {
            Box::pin(async move {
                std::fs::File::open(&self.path)
                    .and_then(|file| file.sync_all())
                    .map_err(|_| FileError::SaveFailed)?;
                Ok("received.txt".into())
            })
        }
        fn discard(&mut self) -> FileFuture<'_, ()> {
            Box::pin(async move {
                if let Some(release) = self.release.take() {
                    release.await.map_err(|_| FileError::SaveFailed)?;
                }
                std::fs::remove_file(&self.path).map_err(|_| FileError::SaveFailed)
            })
        }
    }

    struct Directory(PathBuf);
    impl Directory {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "miocube-storage-test-{}",
                hex::encode(rand::random::<[u8; 16]>())
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Directory {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn offer() -> FileOffer {
        FileOffer {
            selected_destination: false,
            tree_entries: None,
            id: "0123456789abcdef0123456789abcdef".into(),
            name: "received.txt".into(),
            size: 0,
            sha256: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".into(),
        }
    }

    #[tokio::test]
    async fn storage_hash_reads_exact_bounded_slices() {
        struct Source(Vec<u8>);
        impl FileSource for Source {
            fn read_at(&mut self, offset: u64, length: usize) -> FileFuture<'_, Vec<u8>> {
                assert!(length <= STORAGE_CHUNK_BYTES);
                Box::pin(async move { Ok(self.0[offset as usize..][..length].to_vec()) })
            }
        }
        impl FileSink for Source {
            fn write(&mut self, offset: u64, bytes: Vec<u8>) -> FileFuture<'_, ()> {
                assert_eq!(offset, self.0.len() as u64);
                assert!(bytes.len() <= 65536);
                self.0.extend(bytes);
                Box::pin(async { Ok(()) })
            }
            fn save(&mut self) -> FileFuture<'_, String> {
                Box::pin(async { Ok("received.txt".into()) })
            }
            fn discard(&mut self) -> FileFuture<'_, ()> {
                panic!("unexpected cleanup")
            }
        }
        for size in [65535usize, 65536, 65537, 262144, 2097155] {
            let mut source = Source((0..size).map(|i| (i % 251) as u8).collect());
            let expected = hex::encode(Sha256::digest(&source.0));
            assert_eq!(
                source_digest(&mut source, size as u64).await.unwrap(),
                expected
            );
            let mut offer = offer();
            offer.size = size as u64;
            offer.sha256 = expected;
            let proof = Some(*blake3::hash(&source.0).as_bytes());
            verify_reselection(&offer, proof, &mut source, size as u64)
                .await
                .unwrap();
            assert_eq!(
                verify_reselection(&offer, Some([0; 32]), &mut source, size as u64).await,
                Err(FileError::IntegrityMismatch)
            );
            source.0[0] ^= 1;
            assert_eq!(
                verify_reselection(&offer, proof, &mut source, size as u64).await,
                Err(FileError::IntegrityMismatch)
            );
            source.0[0] ^= 1;
            for start in [0, size.min(65536)] {
                let prefix = source.0[..start].to_vec();
                let mut partial = PartialFile::new(offer.clone(), "peer".into(), Source(prefix));
                partial.hash.update(&partial.sink.0);
                partial.offset = start as u64;
                let (mut send, mut upload, mut replies) = DataStream::local(131072);
                let (mut receive, mut response, mut input) = DataStream::local(131072);
                let peer = async {
                    let incoming: FileOffer = receive.read_control().await.unwrap();
                    assert_eq!(incoming, offer);
                    receive_file(&mut receive, &mut partial, |_, _| {})
                        .await
                        .unwrap()
                };
                let (sent, saved, up, down) = tokio::join!(
                    send_file(&mut send, &offer, &mut source, |_, resumed| assert_eq!(
                        resumed,
                        start as u64
                    )),
                    peer,
                    tokio::io::copy(&mut upload, &mut input),
                    tokio::io::copy(&mut response, &mut replies),
                );
                up.unwrap();
                down.unwrap();
                assert_eq!(sent.unwrap(), saved);
                assert_eq!(partial.sink.0, source.0);
            }
        }
    }

    #[test]
    fn settled_upload_does_not_observe_or_cancel_the_next_resume() {
        let tasks = FileTasks::default();
        let offer = offer();
        let status = FileTaskStatus::new(
            offer.id.clone(),
            "send",
            "peer".into(),
            offer.name.clone(),
            offer.size,
        );
        let (_, first) = tasks.begin_send_attempt(status).unwrap();
        tasks.update(&offer.id, |s| s.error = Some(FileError::IntegrityMismatch));
        tasks.finish(&offer.id, &Err(FileError::Paused));
        let (cancel, second) = tasks.begin_resume_attempt(&offer.id).unwrap();
        assert!(!tasks.cancel_attempt(&first));
        assert!(!cancel.is_cancelled());
        let receipt = FileReceipt {
            id: offer.id.clone(),
            size: offer.size,
            sha256: offer.sha256.clone(),
            saved_name: offer.name.clone(),
        };
        tasks.finish(&offer.id, &Ok(receipt.clone()));
        tasks
            .begin_removal(&offer.id, None, false)
            .unwrap()
            .finish();
        assert_eq!(
            tasks.attempt_status(&first).unwrap().error,
            Some(FileError::IntegrityMismatch)
        );
        assert_eq!(
            tasks.attempt_status(&second).unwrap().receipt,
            Some(receipt)
        );
    }

    #[test]
    fn quarantine_and_restart_are_distinct_from_abandonment() {
        let offer = offer();
        let tasks = FileTasks::with_quarantined_sends(["a".repeat(32)]);
        assert_eq!(tasks.retains_send(&"a".repeat(32), "sender", None), None);
        let peer = iroh::SecretKey::generate().public().to_string();
        let record = TaskRecord::<(), (), ()>::Send {
            checkpoint: SendCheckpoint {
                identity: TaskIdentity {
                    offer: offer.clone(),
                    peer: peer.clone(),
                    attempts: 1,
                    guest_grant: None,
                },
                bytes: 0,
                resumed: 0,
                commit_possible: false,
                restart_required: true,
            },
            source: (),
        };
        tasks.restore(&record, None, true).unwrap();
        assert_eq!(tasks.retains_send(&offer.id, &peer, None), Some(true));
        assert_eq!(tasks.retained_actions(&offer.id), [RetainedAction::Abandon]);
        assert!(matches!(
            tasks.begin_resume(&offer.id),
            Err(FileError::RestartRequired)
        ));
        assert!(!tasks.status_for(&offer.id).unwrap().retain_source());
        tasks
            .begin_removal(&offer.id, None, false)
            .unwrap()
            .finish();
        assert_eq!(tasks.retains_send(&offer.id, &peer, None), Some(false));
    }

    #[test]
    fn export_handoff_and_receipt_lookup_outlive_task_history() {
        let offer = offer();
        let identity = TaskIdentity {
            offer: offer.clone(),
            peer: "sender".into(),
            attempts: 1,
            guest_grant: None,
        };
        let receipt = FileReceipt {
            id: offer.id.clone(),
            size: offer.size,
            sha256: offer.sha256.clone(),
            saved_name: offer.name.clone(),
        };
        let saved = TaskRecord::<(), (), _>::Saved {
            identity: identity.clone(),
            receipt: receipt.clone(),
            location: "private",
        };
        let tasks = FileTasks::default();
        tasks.restore(&saved, None, false).unwrap();
        assert!(!saved.evictable_after_export(|_| false));
        let job = saved.received_file().unwrap();
        assert!(saved.evictable_after_export(|key| *key == job.identity));
        for n in 0..TASK_HISTORY {
            let id = n.to_string();
            tasks
                .begin(FileTaskStatus::new(
                    id.clone(),
                    "send",
                    "peer".into(),
                    "failed".into(),
                    1,
                ))
                .unwrap();
            tasks.finish(&id, &Err(FileError::SourceFailed));
        }
        assert!(tasks.status_for(&offer.id).is_none());
        assert_eq!(job.location, "private");
        assert!(
            matches!(tasks.saved_result(&offer, "sender", None, identity.clone(), receipt.clone()), ReceiveResult::Saved { receipt: found } if found == receipt)
        );
        assert!(matches!(
            tasks.saved_result(&offer, "other", None, identity, receipt),
            ReceiveResult::Unknown
        ));
    }

    #[test]
    fn selection_admission_preserves_indices_and_retires_abandoned_items() {
        let items: Vec<_> = ["a", "b", "c", "d", "A (2)"]
            .into_iter()
            .enumerate()
            .map(|(i, name)| (format!("{i:032x}"), name.to_string()))
            .collect();
        let batch = ShareBatch::admit(items, |(id, name)| (id, name)).unwrap();
        assert_eq!(batch.items().len(), 5);
        let lanes = batch.into_lanes();
        assert_eq!(lanes.len(), 4);
        assert_eq!(lanes[0][1].0, 4);
        let mut row = FileTaskStatus::new("0".into(), "send", "peer".into(), "a".into(), 0);
        row.state = FileState::Paused;
        assert!(!row.state.terminal());
        row.retire_share_item(false);
        assert!(row.state.terminal());
    }

    #[test]
    fn clear_partial_is_available_only_to_the_unowned_paused_receive() {
        let tasks = FileTasks::default();
        let offer = offer();
        begin(&tasks, &offer);
        tasks.finish(&offer.id, &Err(FileError::Paused));
        assert_eq!(
            tasks.retained_actions(&offer.id),
            [RetainedAction::ClearPartial]
        );
        let removal = tasks.begin_receive_removal(&offer.id, None).unwrap();
        assert!(tasks.retained_actions(&offer.id).is_empty());
        removal.finish();
        assert!(tasks.retained_actions(&offer.id).is_empty());
    }

    #[test]
    fn tree_inventory_requires_exact_coverage_and_identity() {
        let inventory = || TreeInventory::new([("empty", 1), ("file", 2)]).unwrap();
        let mut tree = inventory();
        tree.observe(&"file", &2).unwrap();
        assert_eq!(tree.finish(), Err(FileError::IntegrityMismatch));
        assert!(inventory().observe(&"notes", &3).is_err());
        assert!(inventory().observe(&"file", &3).is_err());
        let mut tree = inventory();
        tree.observe(&"file", &2).unwrap();
        tree.observe(&"empty", &1).unwrap();
        tree.finish().unwrap();
    }

    #[test]
    fn staging_charges_each_file_and_rolls_back_partial_reservations() {
        use miocube_types::host_ipc::MAX_STAGED_FILE_BYTES as LIMIT;
        let owner = Arc::new(());
        for (size, error) in [(LIMIT + 1, FileError::InvalidFile), (1, FileError::Busy)] {
            let result = reserve_staging([LIMIT, size], |n| {
                if n == LIMIT {
                    Ok(owner.clone())
                } else {
                    Err(FileError::Busy)
                }
            });
            assert_eq!(result.unwrap_err(), error);
            assert_eq!(Arc::strong_count(&owner), 1);
        }
    }

    #[test]
    fn known_occupied_suffixes_keep_the_same_truncation_and_order() {
        let names = saved_names("document.txt", 12, NameUnits::Bytes);
        let resumed = saved_names_from("document.txt", 12, NameUnits::Bytes, 201);
        assert!(names.skip(200).take(4).eq(resumed.take(4)));
    }

    #[tokio::test]
    async fn slot_wait_wakes_at_completion_without_claiming_a_permit() {
        let tasks = FileTasks::default();
        for id in 0..ACTIVE_TASKS {
            tasks
                .begin(FileTaskStatus::new(
                    id.to_string(),
                    "send",
                    "peer".into(),
                    "file".into(),
                    1,
                ))
                .unwrap();
        }
        let mut wait = Box::pin(tasks.wait_for_slot("next"));
        assert!(futures_util::poll!(wait.as_mut()).is_pending());
        tasks.finish("0", &Err(FileError::Cancelled));
        assert!(futures_util::poll!(wait.as_mut()).is_ready());
        assert_eq!(tasks.active_tasks().len(), ACTIVE_TASKS - 1);
    }

    #[tokio::test]
    async fn revisions_distinguish_progress_expiry_and_received_files() {
        let tasks = FileTasks::default();
        let offer = offer();
        let start = tasks.revision();
        let receipts = tasks.receipt_revision();
        begin(&tasks, &offer);
        let opened = tasks.changed_since(start).await;
        assert_eq!(tasks.active_tasks()[0].0, offer.id);
        tasks.update(&offer.id, |s| s.state = FileState::Interrupted);
        let interrupted = tasks.changed_since(opened).await;
        assert_eq!(tasks.interrupted_deadlines()[0].0, offer.id);
        assert_eq!(tasks.receipt_revision(), receipts);
        tasks.finish(
            &offer.id,
            &Ok(FileReceipt {
                id: offer.id.clone(),
                saved_name: offer.name,
                size: 0,
                sha256: offer.sha256,
            }),
        );
        assert_ne!(tasks.changed_since(interrupted).await, interrupted);
        assert_ne!(tasks.receipt_changed_since(receipts).await, receipts);
        assert!(tasks.active_tasks().is_empty());
        assert!(tasks.interrupted_deadlines().is_empty());
        assert_eq!(tasks.received_files()[0].id, offer.id);
    }

    #[test]
    fn directory_count_and_depth_are_bounded_on_fresh_and_rebuilt_state() {
        let mut tree = offer();
        tree.sha256.clear();
        tree.tree_entries = Some(MAX_TREE_ENTRIES);
        assert!(tree.validate().is_ok());
        tree.tree_entries = Some(MAX_TREE_ENTRIES + 1);
        assert_eq!(tree.validate(), Err(FileError::InvalidFile));

        let entries: Vec<_> = (1..=u64::from(MAX_TREE_DEPTH))
            .map(|id| TreeEntry {
                id,
                parent: id - 1,
                name: format!("d{id}"),
                kind: TreeKind::Directory,
            })
            .collect();
        let mut depths = TreeDepths::new();
        for entry in &entries {
            depths.record(entry).unwrap();
        }
        let too_deep = TreeEntry {
            id: u64::from(MAX_TREE_DEPTH) + 1,
            parent: u64::from(MAX_TREE_DEPTH),
            name: "too-deep".into(),
            kind: TreeKind::Directory,
        };
        assert_eq!(depths.depth(&too_deep), Err(FileError::InvalidFile));
        let mut rebuilt = TreeDepths::new();
        for entry in &entries {
            rebuilt.record(entry).unwrap();
        }
        assert_eq!(rebuilt.depth(&too_deep), Err(FileError::InvalidFile));
        let file = TreeEntry {
            kind: TreeKind::File {
                size: 0,
                sha256: "0".repeat(64),
            },
            ..too_deep
        };
        assert_eq!(rebuilt.depth(&file), Ok(None));
    }

    #[tokio::test]
    async fn retained_receive_checks_access_before_contact_and_after_release() {
        use std::cell::Cell;

        for (initial_access, revoked, stopped) in [
            (false, false, false),
            (true, true, false),
            (true, false, true),
        ] {
            let access = Cell::new(initial_access);
            let cancel = CancellationToken::new();
            let contacted = Cell::new(false);
            reconcile_retained_receive(
                || access.get() && !cancel.is_cancelled(),
                async {
                    contacted.set(true);
                    tokio::task::yield_now().await;
                    if revoked {
                        access.set(false);
                    }
                    if stopped {
                        cancel.cancel();
                    }
                    true
                },
                Some(async { panic!("must keep the partial") }),
                async { panic!("must keep the cleared record") },
            )
            .await;
            assert_eq!(contacted.get(), initial_access);
        }
    }

    #[tokio::test]
    async fn offline_or_timed_out_sender_keeps_partial_and_cleared_record() {
        let task = TaskIdentity {
            offer: offer(),
            peer: "sender".into(),
            attempts: 1,
            guest_grant: None,
        };
        for offline in [true, false] {
            let released = sender_released::<(), _>(&task, Duration::from_millis(10), |_| async {
                if offline {
                    Err(FileError::NotSent)
                } else {
                    std::future::pending().await
                }
            });
            reconcile_retained_receive(
                || true,
                released,
                Some(async { panic!("must keep the partial") }),
                async { panic!("must keep the cleared record") },
            )
            .await;
        }
    }

    #[test]
    fn release_for_another_peer_offer_or_grant_cannot_claim_the_partial() {
        let original = TaskIdentity {
            offer: offer(),
            peer: "sender".into(),
            attempts: 1,
            guest_grant: Some(Hash::digest(b"original")),
        };
        let tasks = FileTasks::default();
        let record = TaskRecord::<(), (), ()>::Receive {
            checkpoint: ReceiveCheckpoint {
                identity: original.clone(),
                offset: 0,
                prefix: original.offer.sha256.clone(),
                next_entry: 1,
                current_offset: None,
            },
            location: (),
        };
        tasks.restore(&record, None, false).unwrap();
        let mut other_peer = original.clone();
        other_peer.peer = "other".into();
        let mut other_offer = original.clone();
        other_offer.offer.name = "other.txt".into();
        let mut other_grant = original.clone();
        other_grant.guest_grant = Some(Hash::digest(b"replacement"));
        for stale in [other_peer, other_offer, other_grant] {
            assert!(matches!(
                tasks.begin_receive_removal(&original.offer.id, Some(&stale)),
                Err(FileError::UnknownTask)
            ));
        }
        assert!(
            tasks
                .begin_receive_removal(&original.offer.id, Some(&original))
                .is_ok()
        );
    }

    #[tokio::test]
    async fn released_receive_forgets_only_after_durable_cleanup() {
        use std::cell::RefCell;

        for clear_result in [Some(Err(FileError::SaveFailed)), Some(Ok(())), None] {
            let steps = RefCell::new(Vec::new());
            reconcile_retained_receive(
                || true,
                async {
                    steps.borrow_mut().push("released");
                    true
                },
                clear_result.map(|result| {
                    let steps = &steps;
                    async move {
                        steps.borrow_mut().push("clear");
                        result
                    }
                }),
                async { steps.borrow_mut().push("forget") },
            )
            .await;
            let expected: &[_] = match clear_result {
                Some(Err(_)) => &["released", "clear"],
                Some(Ok(())) => &["released", "clear", "forget"],
                None => &["released", "forget"],
            };
            assert_eq!(steps.into_inner(), expected);
        }
    }

    #[tokio::test]
    async fn follow_up_rechecks_authority_after_storage_before_answering() {
        use std::cell::Cell;
        use tokio::io::AsyncReadExt;

        let offer = offer();
        let guest_grant = Some(Hash::digest(b"original invitation"));
        let tasks = FileTasks::default();
        let receipt = FileReceipt {
            id: offer.id.clone(),
            size: offer.size,
            sha256: offer.sha256.clone(),
            saved_name: offer.name.clone(),
        };
        tasks
            .restore(
                &TaskRecord::<(), (), ()>::Saved {
                    identity: TaskIdentity {
                        offer: offer.clone(),
                        peer: "guest".into(),
                        attempts: 1,
                        guest_grant,
                    },
                    receipt: receipt.clone(),
                    location: (),
                },
                None,
                false,
            )
            .unwrap();

        for resume in [false, true] {
            for denial in [
                None,
                Some(FileError::Rejected),
                Some(FileError::ServiceDisabled),
            ] {
                let request = FileRequest::FollowUp(if resume {
                    FileFollowUp::Resume {
                        offer: offer.clone(),
                    }
                } else {
                    FileFollowUp::CheckResult {
                        offer: offer.clone(),
                    }
                });
                let access = Cell::new(Ok(()));
                let (release, waiting) = tokio::sync::oneshot::channel();
                let (stream, mut reply, _) = DataStream::local(4096);
                let mut stream = FileStream::from_data(stream);
                let mut answer = Box::pin(request.transfer_or_answer(
                    &mut stream,
                    &tasks,
                    "guest",
                    guest_grant,
                    || access.get(),
                    |_| async {
                        waiting.await.unwrap();
                        ReceiveCleanup::Untracked
                    },
                ));
                assert!(futures_util::poll!(answer.as_mut()).is_pending());
                access.set(denial.map_or(Ok(()), Err));
                release.send(()).unwrap();
                let transfer = answer.await;
                if resume && denial.is_none() {
                    assert!(transfer.unwrap().retained_only());
                    continue;
                }
                assert!(transfer.is_none());
                let mut bytes = vec![0; reply.read_u32().await.unwrap() as usize];
                reply.read_exact(&mut bytes).await.unwrap();
                if resume {
                    assert!(matches!(
                        serde_json::from_slice::<Reply>(&bytes).unwrap(),
                        Reply::Failed { reason } if Some(reason) == denial
                    ));
                } else {
                    let result: ReceiveResult = serde_json::from_slice(&bytes).unwrap();
                    if denial.is_some() {
                        assert!(matches!(result, ReceiveResult::Unknown));
                    } else {
                        assert!(
                            matches!(result, ReceiveResult::Saved { receipt: r } if r == receipt)
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn unresolved_check_retains_a_possible_commit_or_an_explicit_lookup() {
        for (commit_possible, check_only) in [(true, false), (false, true), (true, true)] {
            for outcome in [
                Err(FileError::Cancelled),
                Err(FileError::AccessRevoked),
                Err(FileError::Interrupted),
                Ok(ReceiveResult::Unknown),
                Ok(ReceiveResult::Pending),
            ] {
                assert_eq!(
                    after_result_check(outcome, commit_possible, check_only),
                    ContinueFrom::Unconfirmed
                );
            }
        }
        assert_eq!(
            after_result_check(Err(FileError::Cancelled), false, false),
            ContinueFrom::Finish(Err(FileError::Cancelled))
        );
        assert_eq!(
            after_result_check(Ok(ReceiveResult::Unknown), false, false),
            ContinueFrom::Resume
        );
    }

    #[tokio::test]
    async fn saved_lookup_settles_only_its_own_receipt_before_cleanup() {
        #[derive(Default)]
        struct Journal {
            sent: Mutex<Option<SettledSend>>,
            events: Mutex<Vec<&'static str>>,
            fail_write: bool,
        }

        impl ReceiptJournal for Journal {
            fn persist<'a>(&'a self, sent: &'a SettledSend) -> FileFuture<'a, ()> {
                Box::pin(async move {
                    self.events.lock().unwrap().push("write");
                    if self.fail_write {
                        return Err(FileError::SaveFailed);
                    }
                    *self.sent.lock().unwrap() = Some(sent.clone());
                    Ok(())
                })
            }

            fn prune<'a>(&'a self, _: &'a SettledSend) -> FileFuture<'a, ()> {
                Box::pin(async move {
                    self.events.lock().unwrap().push("prune");
                    Err(FileError::SaveFailed)
                })
            }

            fn diagnostic(&self, _: &str, operation: &'static str, error: FileError) {
                assert_eq!(error, FileError::SaveFailed);
                self.events.lock().unwrap().push(operation);
            }
        }

        let offer = offer();
        let checkpoint = TaskRecord::<(), (), ()>::Send {
            checkpoint: SendCheckpoint {
                identity: TaskIdentity {
                    offer: offer.clone(),
                    peer: iroh::SecretKey::generate().public().to_string(),
                    attempts: 1,
                    guest_grant: None,
                },
                bytes: offer.size,
                resumed: 0,
                commit_possible: true,
                restart_required: false,
            },
            source: (),
        };
        for (mismatch, fail_write) in [(true, false), (false, true), (false, false)] {
            let tasks = FileTasks::default();
            tasks.restore(&checkpoint, None, true).unwrap();
            tasks.begin_resume(&offer.id).unwrap();
            let receipt = FileReceipt {
                id: if mismatch {
                    "another-task".into()
                } else {
                    offer.id.clone()
                },
                size: offer.size,
                sha256: offer.sha256.clone(),
                saved_name: offer.name.clone(),
            };
            let saved = ReceiveResult::Saved {
                receipt: receipt.clone(),
            };
            let ContinueFrom::Finish(mut result) = after_result_check(Ok(saved), true, true) else {
                panic!("expected receipt for settlement");
            };
            let journal = Journal {
                fail_write,
                ..Journal::default()
            };
            let action = tasks
                .after_send(&offer, false, true, true, &mut result, &journal)
                .await
                .unwrap();
            tasks.finish(&offer.id, &result);
            let live = tasks.status_for(&offer.id).unwrap();
            let events = journal.events.into_inner().unwrap();
            if mismatch {
                assert!(matches!(action, AfterSend::Keep(None)));
                assert!(events.is_empty());
                assert_eq!(live.state, FileState::ResultUnconfirmed);
                assert!(live.can_check_saved && live.receipt.is_none());
                continue;
            }
            assert!(matches!(action, AfterSend::Done));
            assert_eq!(live.state, FileState::Complete);
            assert_eq!(live.receipt.as_ref(), Some(&receipt));
            assert!(!live.can_check_saved && live.error.is_none());
            let reopened = FileTasks::default();
            if fail_write {
                assert_eq!(events, ["write", "persist receipt"]);
                reopened.restore(&checkpoint, None, true).unwrap();
                let restored = reopened.status_for(&offer.id).unwrap();
                assert_eq!(restored.state, FileState::ResultUnconfirmed);
                assert!(restored.can_check_saved && restored.receipt.is_none());
            } else {
                assert_eq!(events, ["write", "prune", "prune checkpoint"]);
                let record =
                    TaskRecord::<(), (), ()>::Sent(journal.sent.into_inner().unwrap().unwrap());
                record.validate().unwrap();
                assert!(record.evictable());
                reopened.restore(&record, None, false).unwrap();
                assert_eq!(reopened.status_for(&offer.id).unwrap(), live);
                assert!(reopened.begin_resume(&offer.id).is_err());
            }
        }
    }

    #[tokio::test]
    async fn resume_result_lookup_keeps_unconfirmed_states() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for reason in [
            FileError::NotSent,
            FileError::ResultUnconfirmed,
            FileError::Rejected,
        ] {
            let result = FileTasks::default()
                .check_saved_before_resume(
                    &offer(),
                    Duration::from_secs(1),
                    true,
                    false,
                    &CancellationToken::new(),
                    |_| async move {
                        let (stream, mut request, mut response) = DataStream::local(4096);
                        tokio::spawn(async move {
                            let mut received = Vec::new();
                            request.read_to_end(&mut received).await.unwrap();
                            let data =
                                serde_json::to_vec(&ReceiveResult::Failed { reason }).unwrap();
                            response
                                .write_all(&(data.len() as u32).to_be_bytes())
                                .await
                                .unwrap();
                            response.write_all(&data).await.unwrap();
                        });
                        Ok::<_, FileError>((
                            SendStream::new((), None, |_| {}),
                            FileStream::from_data(stream),
                        ))
                    },
                )
                .await;
            if reason == FileError::Rejected {
                assert!(matches!(
                    result,
                    ContinueFrom::Finish(Err(FileError::Rejected))
                ));
            } else {
                assert!(matches!(result, ContinueFrom::Unconfirmed));
            }
        }
    }

    #[tokio::test]
    async fn final_progress_skips_only_an_identical_durable_fence() {
        use tokio::io::AsyncWriteExt;
        #[derive(Default)]
        struct Sink(Vec<u64>);
        impl FileSink for Sink {
            fn write(&mut self, _: u64, _: Vec<u8>) -> FileFuture<'_, ()> {
                Box::pin(async { Ok(()) })
            }
            fn persist<'a>(&'a mut self, checkpoint: &'a ReceiveCheckpoint) -> FileFuture<'a, ()> {
                self.0.push(checkpoint.offset);
                Box::pin(async { Ok(()) })
            }
            fn save(&mut self) -> FileFuture<'_, String> {
                Box::pin(async { Ok("received.txt".into()) })
            }
            fn discard(&mut self) -> FileFuture<'_, ()> {
                panic!("unexpected cleanup")
            }
        }
        for count in 0..=2usize {
            let mut offer = offer();
            offer.size = count as u64;
            offer.sha256 = hex::encode(Sha256::digest(vec![42; count]));
            let tasks = FileTasks::default();
            begin(&tasks, &offer);
            let mut partial = PartialFile::durable(offer, "peer".into(), Sink::default());
            partial.persist_progress(Some(&tasks), true).await.unwrap();
            let (stream, _out, mut tx) = DataStream::local(4096);
            for _ in 0..count {
                tx.write_all(&[0, 0, 0, 1, 42]).await.unwrap();
            }
            tx.write_all(&[0; 4]).await.unwrap();
            let receipt = save_file(
                &mut FileStream::from_data(stream),
                &mut partial,
                Some(&tasks),
                |_, _| {},
            )
            .await
            .unwrap();
            assert_eq!(receipt.size, count as u64);
            assert_eq!(partial.sink.0, (0..=count as u64).collect::<Vec<_>>());
        }
    }

    #[tokio::test]
    async fn receipt_journal_failure_always_defers_durable_publications() {
        use tokio::io::AsyncReadExt;
        #[derive(Clone)]
        struct LocalTransport;
        impl FileTransport for LocalTransport {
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
        struct Published {
            journaled: bool,
        }
        impl FileSink for Published {
            fn publication_committed(&self) -> bool {
                self.journaled
            }
            fn write(&mut self, _: u64, _: Vec<u8>) -> FileFuture<'_, ()> {
                Box::pin(async { Ok(()) })
            }
            fn save(&mut self) -> FileFuture<'_, String> {
                Box::pin(async { Ok("received.txt".into()) })
            }
            fn discard(&mut self) -> FileFuture<'_, ()> {
                panic!("published file must not be discarded")
            }
            fn persist_receipt<'a>(
                &'a mut self,
                _: &'a ReceiveCheckpoint,
                _: &'a FileReceipt,
            ) -> FileFuture<'a, ()> {
                Box::pin(async { Err(FileError::SaveFailed) })
            }
        }
        let offer = offer();
        let receipt = FileReceipt {
            id: offer.id.clone(),
            size: offer.size,
            sha256: offer.sha256.clone(),
            saved_name: offer.name.clone(),
        };
        for journaled in [true, false] {
            let tasks = FileTasks::default();
            begin(&tasks, &offer);
            let mut partial =
                PartialFile::durable(offer.clone(), "peer".into(), Published { journaled });
            partial.receipt = Some(receipt.clone());
            let (stream, mut reply, _incoming) = DataStream::local(4096);
            let mut stream = FileStream::from_data(stream);
            let result =
                run_receive(&mut stream, &mut partial, &tasks, &LocalTransport, false).await;
            assert_eq!(result, Err(FileError::Paused));
            assert!(partial.receipt.is_none());
            discard_partial(&mut partial, &tasks, FileError::Cancelled).await;
            let status = tasks.status_for(&offer.id).unwrap();
            assert_eq!(status.state, FileState::Paused);
            assert!(status.receipt.is_none());
            drop(stream);
            assert_eq!(reply.read(&mut [0]).await.unwrap(), 0);
        }
    }

    fn begin(tasks: &FileTasks, offer: &FileOffer) {
        tasks
            .begin(FileTaskStatus::new(
                offer.id.clone(),
                "receive",
                "peer".into(),
                offer.name.clone(),
                offer.size,
            ))
            .unwrap();
    }

    #[tokio::test]
    async fn preparation_cancellation_waits_for_storage_cleanup() {
        let directory = Directory::new();
        let path = directory.0.join(".partial");
        std::fs::write(&path, b"partial").unwrap();
        let (release, waiting) = tokio::sync::oneshot::channel();
        let mut sink = Storage {
            path: path.clone(),
            release: Some(waiting),
        };
        let tasks = FileTasks::default();
        let offer = offer();
        begin(&tasks, &offer);
        tasks.cancel(&offer.id).unwrap();
        let mut cleanup = Box::pin(reject_prepared(
            &mut sink,
            &tasks,
            &offer.id,
            FileError::Cancelled,
        ));
        assert!(futures_util::poll!(cleanup.as_mut()).is_pending());
        assert_eq!(tasks.status()[0].state, FileState::Cancelling);
        assert!(path.is_file());
        release.send(()).unwrap();
        assert_eq!(cleanup.await, FileError::Cancelled);
        assert_eq!(tasks.status()[0].state, FileState::Cancelled);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn preparation_cleanup_failure_reports_save_failed() {
        let directory = Directory::new();
        let mut sink = Storage {
            path: directory.0.clone(),
            release: None,
        };
        let tasks = FileTasks::default();
        let offer = offer();
        begin(&tasks, &offer);
        tasks.cancel(&offer.id).unwrap();
        assert_eq!(
            reject_prepared(&mut sink, &tasks, &offer.id, FileError::Cancelled).await,
            FileError::SaveFailed
        );
        let status = &tasks.status()[0];
        assert_eq!(status.state, FileState::Failed);
        assert_eq!(status.error, Some(FileError::SaveFailed));
        assert!(status.receipt.is_none());
        assert!(directory.0.is_dir());
        tasks.fail_receive(&offer.id, FileError::Cancelled);
        assert_eq!(tasks.status()[0].error, Some(FileError::SaveFailed));
    }

    #[tokio::test]
    async fn retained_expiry_cleanup_failure_reports_save_failed() {
        let directory = Directory::new();
        let tasks = FileTasks::default();
        let offer = offer();
        begin(&tasks, &offer);
        tasks.update(&offer.id, |status| status.state = FileState::Interrupted);
        let mut partial = PartialFile::new(
            offer,
            "peer".into(),
            Storage {
                path: directory.0.clone(),
                release: None,
            },
        );
        discard_partial(&mut partial, &tasks, FileError::Interrupted).await;
        let status = &tasks.status()[0];
        assert_eq!(status.state, FileState::Failed);
        assert_eq!(status.error, Some(FileError::SaveFailed));
        assert!(status.receipt.is_none());
    }

    #[tokio::test]
    async fn resumed_approval_refusal_joins_retained_storage_before_terminal() {
        let directory = Directory::new();
        let path = directory.0.join(".partial");
        std::fs::write(&path, b"partial").unwrap();
        let tasks = FileTasks::default();
        let offer = offer();
        let mut original = tasks.begin_guest_receive(&offer, "peer").unwrap();
        tasks.decide_file(&offer.id, true).unwrap();
        original.preparing();
        tasks.update(&offer.id, |status| status.state = FileState::Interrupted);
        drop(original);
        // Dropping an unprepared resume retains its cleanup/expiry ownership.
        drop(tasks.begin_guest_receive(&offer, "peer").unwrap());
        assert_eq!(tasks.status()[0].state, FileState::Interrupted);
        let resumed = tasks.begin_guest_receive(&offer, "peer").unwrap();
        let (release, waiting) = tokio::sync::oneshot::channel();
        let mut partial = PartialFile::new(
            offer.clone(),
            "peer".into(),
            Storage {
                path: path.clone(),
                release: Some(waiting),
            },
        );
        let mut cleanup = Box::pin(reject_owned_partial(
            &mut partial,
            &tasks,
            &offer,
            "peer",
            FileError::Interrupted,
        ));
        assert!(futures_util::poll!(cleanup.as_mut()).is_pending());
        assert!(!tasks.status()[0].state.terminal());
        assert!(path.is_file());
        assert!(!tasks.expired(&offer.id));
        release.send(()).unwrap();
        assert!(cleanup.await);
        assert_eq!(tasks.status()[0].state, FileState::Failed);
        assert_eq!(tasks.status()[0].error, Some(FileError::Interrupted));
        assert!(tasks.status()[0].receipt.is_none());
        assert!(!path.exists());
        drop(resumed);
    }

    #[tokio::test]
    async fn evicted_summary_mismatch_preserves_committed_file_and_finishes_new_owner() {
        let directory = Directory::new();
        let path = directory.0.join("saved");
        std::fs::write(&path, b"").unwrap();
        let tasks = FileTasks::default();
        let offer = offer();
        let receipt = FileReceipt {
            id: offer.id.clone(),
            size: offer.size,
            sha256: offer.sha256.clone(),
            saved_name: offer.name.clone(),
        };
        let mut original = tasks.begin_receive(&offer, "peer").unwrap();
        original.preparing();
        tasks.finish(&offer.id, &Ok(receipt.clone()));
        drop(original);
        let replay = tasks.begin_receive(&offer, "peer").unwrap();
        assert_eq!(replay.completed_receipt(), Some(receipt.clone()));
        drop(replay);
        for number in 0..TASK_HISTORY {
            let id = format!("{number:032x}");
            tasks
                .begin(FileTaskStatus::new(
                    id.clone(),
                    "send",
                    "other".into(),
                    "other.bin".into(),
                    0,
                ))
                .unwrap();
            tasks.finish(&id, &Err(FileError::Cancelled));
        }
        assert!(tasks.status_for(&offer.id).is_none());
        let mut partial = PartialFile::new(
            offer.clone(),
            "peer".into(),
            Storage {
                path: path.clone(),
                release: None,
            },
        );
        partial.receipt = Some(receipt.clone());
        let mut changed = offer.clone();
        changed.name = "different.bin".into();
        let mut incoming = tasks.begin_receive(&changed, "peer").unwrap();
        incoming.preparing();
        assert!(
            !reject_owned_partial(&mut partial, &tasks, &changed, "peer", FileError::Rejected)
                .await
        );
        discard_partial(&mut partial, &tasks, FileError::Cancelled).await;
        let status = tasks.status_for(&offer.id).unwrap();
        assert_eq!(status.state, FileState::Failed);
        assert_eq!(status.error, Some(FileError::Rejected));
        assert!(status.receipt.is_none());
        assert!(path.is_file());
        assert_eq!(partial.receipt, Some(receipt));
        drop(incoming);
    }

    #[test]
    fn file_offer_rejects_uppercase_task_id_and_sha256() {
        let valid = offer();
        assert!(valid.validate().is_ok());

        let mut upper_id = valid.clone();
        upper_id.id = upper_id.id.to_ascii_uppercase();
        assert_eq!(upper_id.validate(), Err(FileError::InvalidFile));

        let mut mixed_id = valid.clone();
        mixed_id.id.replace_range(0..1, "A");
        assert_eq!(mixed_id.validate(), Err(FileError::InvalidFile));

        let mut upper_sha = valid;
        upper_sha.sha256 = upper_sha.sha256.to_ascii_uppercase();
        assert_eq!(upper_sha.validate(), Err(FileError::InvalidFile));
    }

    #[tokio::test]
    async fn run_send_receipt_timeout_teardown_respects_cancel_without_waiting_for_member_close() {
        #[derive(Clone)]
        struct HangingMemberTransport;
        impl FileTransport for HangingMemberTransport {
            fn status(&self) -> serde_json::Value {
                serde_json::json!({})
            }
            fn abort(&self, _code: u32, _reason: &[u8]) {}
            fn closed(&self) -> impl std::future::Future<Output = ()> + Send {
                futures_util::future::pending()
            }
            fn peer_error(&self) -> Option<FileError> {
                None
            }
            fn member_file(&self) -> bool {
                true
            }
            fn finally_interrupted(&self) -> bool {
                false
            }
        }

        struct InterruptedUpload;
        impl FileUpload for InterruptedUpload {
            fn transfer<'a>(
                &'a mut self,
                _stream: FileStream,
                _offer: &'a FileOffer,
                _progress: &'a mut SendProgress<'_>,
            ) -> FileFuture<'a, FileReceipt, SendError> {
                Box::pin(async { Err(SendError::Unconfirmed(FileError::Interrupted)) })
            }
        }

        let tasks = Arc::new(FileTasks::default());
        let offer = offer();
        tasks
            .begin(FileTaskStatus::new(
                offer.id.clone(),
                "send",
                "peer".into(),
                offer.name.clone(),
                offer.size,
            ))
            .unwrap();
        let cancel_tasks = tasks.clone();
        let cancel_id = offer.id.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            let _ = cancel_tasks.cancel(&cancel_id);
        });

        let mut upload = InterruptedUpload;
        let started = Instant::now();
        let outcome = tokio::time::timeout(
            Duration::from_millis(500),
            run_send(
                &tasks,
                &offer,
                Duration::from_secs(5),
                false,
                |_deadline| async {
                    let (stream, _outbound, _peer) = DataStream::local(1024);
                    Ok((
                        SendStream {
                            connection: HangingMemberTransport,
                            guest_grant: None,
                            end: |_| {},
                        },
                        FileStream::from_data(stream),
                    ))
                },
                &mut upload,
                None,
            ),
        )
        .await
        .expect("run_send must not hang indefinitely on member connection.closed()");
        assert_eq!(outcome, Err(FileError::Cancelled));
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[tokio::test]
    async fn interrupted_guest_resume_releases_or_holds_the_owner_for_racing_cancel() {
        #[derive(Clone)]
        struct Disconnect {
            // Inject stop after the wait selects closed, before the release lock.
            cancel: Option<(Arc<FileTasks>, String)>,
        }
        impl FileTransport for Disconnect {
            fn status(&self) -> serde_json::Value {
                serde_json::Value::Null
            }
            fn abort(&self, _: u32, _: &[u8]) {}
            async fn closed(&self) {}
            fn peer_error(&self) -> Option<FileError> {
                if let Some((tasks, id)) = &self.cancel {
                    assert_eq!(
                        tasks.stop_for_host(id, FileError::Cancelled),
                        Ok(FileStop::Signalled)
                    );
                }
                None
            }
        }

        let tasks = Arc::new(FileTasks::default());
        let request = ReceiveOffer {
            offer: &FileOffer {
                size: 2,
                sha256: hex::encode(Sha256::digest(b"ab")),
                ..offer()
            },
            mode: ReceiveMode::Retained,
            guest_grant: Some(Hash::digest(b"invitation")),
        };
        let id = &request.offer.id;
        let mut first = tasks
            .reserve_receive(
                request.offer,
                "guest",
                false,
                ReceiveMode::Offer,
                request.guest_grant,
            )
            .unwrap();
        first.preparing();
        tasks.update(id, |task| {
            task.state = FileState::Paused;
            task.bytes = 1;
        });
        drop(first);

        for cancelling in [false, true] {
            let connection = Disconnect {
                cancel: cancelling.then(|| (tasks.clone(), id.clone())),
            };
            let cleanup = CancellationToken::new();
            let release = &cleanup;
            let tasks = tasks.as_ref();
            let mut attempt = Box::pin(request.begin_preparation(
                tasks,
                "guest",
                true,
                &connection,
                |reason| async move {
                    assert!(cancelling);
                    assert_eq!(reason, FileError::Cancelled);
                    release.cancelled().await;
                    tasks.fail_receive(id, reason);
                },
            ));
            if cancelling {
                assert!(futures_util::poll!(attempt.as_mut()).is_pending());
                assert_eq!(tasks.status_for(id).unwrap().state, FileState::Cancelling);
                assert!(matches!(
                    tasks.reserve_receive(
                        request.offer,
                        "guest",
                        true,
                        request.mode,
                        request.guest_grant
                    ),
                    Err(FileError::Busy)
                ));
                cleanup.cancel();
            }
            assert!(matches!(
                attempt.await,
                Err(Reply::Failed {
                    reason: FileError::Interrupted
                })
            ));
            let status = tasks.status_for(id).unwrap();
            assert_eq!(
                status.state,
                if cancelling {
                    FileState::Cancelled
                } else {
                    FileState::Paused
                }
            );
            assert_eq!(status.bytes, 1);
        }
    }

    #[test]
    fn checked_receipt_accepts_suffixed_directory_name_and_rejects_unrelated_name() {
        let mut dir_offer = offer();
        dir_offer.name = "project".into();
        dir_offer.tree_entries = Some(2);
        let original = FileReceipt {
            id: dir_offer.id.clone(),
            size: dir_offer.size,
            sha256: dir_offer.sha256.clone(),
            saved_name: "project".into(),
        };
        let suffixed = FileReceipt {
            saved_name: "project (2)".into(),
            ..original.clone()
        };
        let unrelated = FileReceipt {
            saved_name: "other".into(),
            ..original.clone()
        };
        assert_eq!(checked_receipt(&dir_offer, original.clone()), Ok(original));
        assert_eq!(checked_receipt(&dir_offer, suffixed.clone()), Ok(suffixed));
        assert_eq!(
            checked_receipt(&dir_offer, unrelated),
            Err(FileError::IntegrityMismatch)
        );
    }

    #[tokio::test]
    async fn guest_resume_on_completed_receive_preserves_complete_state_without_reapproval() {
        let tasks = FileTasks::default();
        let offer = offer();
        let receipt = FileReceipt {
            id: offer.id.clone(),
            size: offer.size,
            sha256: offer.sha256.clone(),
            saved_name: offer.name.clone(),
        };
        let mut first = tasks
            .reserve_receive(&offer, "guest-peer", true, ReceiveMode::Direct, None)
            .unwrap();
        assert_eq!(
            tasks.status_for(&offer.id).unwrap().state,
            FileState::AwaitingApproval
        );
        assert!(tasks.decide_file(&offer.id, true).unwrap());
        first.preparing();
        tasks.finish_receive(&offer, "guest-peer", None, &Ok(receipt.clone()));
        drop(first);

        let reservation = tasks
            .reserve_receive(&offer, "guest-peer", true, ReceiveMode::Retained, None)
            .unwrap();
        assert_eq!(
            tasks.status_for(&offer.id).unwrap().state,
            FileState::Complete
        );
        assert_eq!(reservation.completed_receipt(), Some(receipt.clone()));

        #[derive(Clone)]
        struct IdleTransport;
        impl FileTransport for IdleTransport {
            fn status(&self) -> serde_json::Value {
                serde_json::json!({})
            }
            fn abort(&self, _code: u32, _reason: &[u8]) {}
            fn closed(&self) -> impl std::future::Future<Output = ()> + Send {
                futures_util::future::pending()
            }
            fn peer_error(&self) -> Option<FileError> {
                None
            }
        }
        let reply = tokio::time::timeout(
            Duration::from_millis(200),
            reservation.begin_preparation(&IdleTransport, |_| async {
                panic!("a completed receive must not be cleaned up");
            }),
        )
        .await
        .expect("completed receive resume must not block for approval");
        assert!(matches!(reply, Err(Reply::Saved { receipt: saved }) if saved == receipt));
        assert_eq!(
            tasks.status_for(&offer.id).unwrap().state,
            FileState::Complete
        );
        assert_eq!(tasks.status_for(&offer.id).unwrap().receipt, Some(receipt));
    }

    #[tokio::test]
    async fn member_receive_interrupted_without_carrier_end_preserves_partial_and_aborts_flow() {
        use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
        use tokio::io::AsyncWriteExt;

        #[derive(Clone)]
        struct LiveMemberTransport {
            aborted_code: Arc<AtomicU32>,
            closed_notify: Arc<tokio::sync::Notify>,
        }
        impl FileTransport for LiveMemberTransport {
            fn status(&self) -> serde_json::Value {
                serde_json::json!({})
            }
            fn abort(&self, code: u32, _reason: &[u8]) {
                self.aborted_code.store(code, Ordering::Release);
                self.closed_notify.notify_waiters();
            }
            fn closed(&self) -> impl std::future::Future<Output = ()> + Send {
                let notify = self.closed_notify.clone();
                async move {
                    notify.notified().await;
                }
            }
            fn peer_error(&self) -> Option<FileError> {
                None
            }
            fn member_file(&self) -> bool {
                true
            }
            fn finally_interrupted(&self) -> bool {
                false
            }
        }

        struct RecordingSink {
            written: Vec<u8>,
            discarded: Arc<AtomicBool>,
        }
        impl FileSink for RecordingSink {
            fn write(&mut self, offset: u64, bytes: Vec<u8>) -> FileFuture<'_, ()> {
                Box::pin(async move {
                    assert_eq!(offset as usize, self.written.len());
                    self.written.extend_from_slice(&bytes);
                    Ok(())
                })
            }
            fn save(&mut self) -> FileFuture<'_, String> {
                Box::pin(async { Ok("sample.bin".into()) })
            }
            fn discard(&mut self) -> FileFuture<'_, ()> {
                Box::pin(async {
                    self.discarded.store(true, Ordering::Release);
                    Ok(())
                })
            }
        }

        let tasks = FileTasks::default();
        let payload = b"hello partial bytes";
        let mut offer = offer();
        offer.size = payload.len() as u64;
        offer.sha256 = hex::encode(Sha256::digest(payload));

        let mut reservation = tasks
            .reserve_receive(&offer, "member-peer", false, ReceiveMode::Direct, None)
            .unwrap();
        reservation.preparing();

        let (data_stream, mut peer_read, mut peer_write) = DataStream::local(4096);
        let mut file_stream = FileStream::from_data(data_stream);
        let discarded = Arc::new(AtomicBool::new(false));
        let mut partial = PartialFile::new(
            offer.clone(),
            "member-peer".into(),
            RecordingSink {
                written: Vec::new(),
                discarded: discarded.clone(),
            },
        );
        let aborted_code = Arc::new(AtomicU32::new(0));
        let transport = LiveMemberTransport {
            aborted_code: aborted_code.clone(),
            closed_notify: Arc::new(tokio::sync::Notify::new()),
        };

        // Peer sends only the first 5 bytes of the body then closes the body
        // stream prematurely without a carrier-level FILE_END.
        let sender = tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let mut len = [0u8; 4];
            peer_read.read_exact(&mut len).await.unwrap();
            let mut ready = vec![0u8; u32::from_be_bytes(len) as usize];
            peer_read.read_exact(&mut ready).await.unwrap();
            let chunk = &payload[..5];
            peer_write
                .write_all(&(chunk.len() as u32).to_be_bytes())
                .await
                .unwrap();
            peer_write.write_all(chunk).await.unwrap();
            peer_write.shutdown().await.unwrap();
            drop(peer_write);
        });

        let result = run_receive(&mut file_stream, &mut partial, &tasks, &transport, false).await;
        sender.await.unwrap();

        assert_eq!(result, Err(FileError::Paused));
        assert!(!discarded.load(Ordering::Acquire));
        assert_eq!(partial.offset, 5);
        assert_eq!(partial.sink.written, &payload[..5]);
        assert_eq!(
            tasks.status_for(&offer.id).unwrap().state,
            FileState::Paused
        );
        assert_eq!(
            aborted_code.load(Ordering::Acquire),
            stop_code(FileError::Interrupted)
        );
    }

    #[tokio::test]
    async fn member_receive_interrupted_after_carrier_close_discards_partial() {
        use tokio::io::AsyncWriteExt;

        #[derive(Clone)]
        struct ClosedMemberTransport;
        impl FileTransport for ClosedMemberTransport {
            fn status(&self) -> serde_json::Value {
                serde_json::Value::Null
            }
            fn abort(&self, _code: u32, _reason: &[u8]) {}
            fn peer_error(&self) -> Option<FileError> {
                None
            }
            fn member_file(&self) -> bool {
                true
            }
            // Local admission revocation already closed the carrier without a file stop reason.
            async fn closed(&self) {}
        }

        let payload = b"hello partial bytes";
        let chunk = &payload[..5];
        let mut offer = offer();
        offer.size = payload.len() as u64;
        offer.sha256 = hex::encode(Sha256::digest(payload));
        let tasks = FileTasks::default();
        let peer = "member-peer";
        let mut reservation = tasks
            .reserve_receive(&offer, peer, false, ReceiveMode::Direct, None)
            .unwrap();
        reservation.preparing();

        let directory = Directory::new();
        let path = directory.0.join("partial");
        std::fs::File::create(&path).unwrap();
        let mut partial = PartialFile::new(
            offer.clone(),
            peer.into(),
            Storage {
                path: path.clone(),
                release: None,
            },
        );
        let (stream, _peer_read, mut peer_write) = DataStream::local(4096);
        let mut stream = FileStream::from_data(stream);
        peer_write
            .write_all(&(chunk.len() as u32).to_be_bytes())
            .await
            .unwrap();
        peer_write.write_all(chunk).await.unwrap();
        peer_write.shutdown().await.unwrap();

        let result = run_receive(
            &mut stream,
            &mut partial,
            &tasks,
            &ClosedMemberTransport,
            false,
        )
        .await;

        assert_eq!(result, Err(FileError::Interrupted));
        let status = tasks.status_for(&offer.id).unwrap();
        assert_eq!(status.bytes, chunk.len() as u64);
        assert_eq!(status.state, FileState::Failed);
        assert_eq!(status.error, Some(FileError::Interrupted));
        assert!(!path.try_exists().unwrap());
    }
}

//! Native filesystem adapter for the shared file operation. No file bytes pass
//! through a host control response; the node reads, streams and saves them.
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    sync::{Arc, Mutex},
    time::Duration,
};

use iroh::EndpointAddr;
use p2panda_core::Hash;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
};

#[cfg(feature = "nat-lab-test-hooks")]
use crate::data_stream::DataStream;
use crate::{
    business_channel::ChannelContext,
    channel_stream::MemberPair,
    data_stream::CHUNK_BYTES,
    file_transfer::{
        self, ACTIVE_TASKS, FileError, FileFuture, FileOffer, FileReceipt, FileRequest, FileScope, FileSink,
        FileSource, FileTaskStatus, FileTasks, FileUpload, NameUnits, PartialFile, ReceiveCheckpoint, Reply,
        SendError, SendProgress, SendStream,
        channel::{self, FileChannels, FileFlow, Purpose},
    },
    native_member_services::{MemberService, PeerDials, ServiceTransport},
    resources::ResourceEndpoint,
};

mod journal;
mod share;
mod tree;
pub(crate) mod tree_fs;
use tree::{Outgoing, Root, TreeSink};
pub use share::{FileShareItem, FileShareItemOutcome, FileShareStatus, OwnedFileSelection};

pub struct FileSelection {
    pub(crate) name: String,
    pub(crate) size: u64,
    pub(crate) source: NativeSource,
    pub(crate) path: PathBuf,
}

impl FileSelection {
    /// Capture the selected file object now. Later opens of its old path
    /// may refer to another selection, especially during a retry.
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, FileError> {
        let path = std::path::absolute(path).map_err(|_| FileError::SourceFailed)?;
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| file_transfer::is_basename(name))
            .ok_or(FileError::InvalidFile)?
            .to_owned();
        let mut options = tokio::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
        let file = options
            .open(&path)
            .await
            .map_err(|_| FileError::SourceFailed)?;
        let metadata = file.metadata().await.map_err(|_| FileError::SourceFailed)?;
        if !metadata.is_file() {
            return Err(FileError::SourceFailed);
        }
        let size = metadata.len();
        Ok(Self {
            name,
            size,
            source: NativeSource::new(file, size),
            path,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    #[cfg(windows)]
    pub fn path_from_drop(uri: &str) -> Option<PathBuf> {
        url::Url::parse(uri).ok()?.to_file_path().ok()
    }
}

pub(crate) struct NativeSource {
    file: File,
    size: u64,
    cursor: Option<u64>,
}

impl NativeSource {
    pub(crate) fn new(file: File, size: u64) -> Self {
        Self {
            file,
            size,
            cursor: None,
        }
    }
}

impl FileSource for NativeSource {
    fn read_at(&mut self, offset: u64, length: usize) -> FileFuture<'_, Vec<u8>> {
        Box::pin(async move {
            if offset + length as u64 == self.size
                && self
                    .file
                    .metadata()
                    .await
                    .map_err(|_| FileError::SourceFailed)?
                    .len()
                    != self.size
            {
                return Err(FileError::SourceFailed);
            }
            if self.cursor != Some(offset) {
                self.cursor = None;
                self.file
                    .seek(io::SeekFrom::Start(offset))
                    .await
                    .map_err(|_| FileError::SourceFailed)?;
            }
            let mut bytes = vec![0; length];
            if self.file.read_exact(&mut bytes).await.is_err() {
                self.cursor = None;
                return Err(FileError::SourceFailed);
            }
            self.cursor = Some(offset + length as u64);
            Ok(bytes)
        })
    }
}

// A resumable receive owns the temporary file object, not just its pathname.
// Publication and cleanup must not act on a replacement at that name.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct FileIdentity(u64, u64);

#[cfg(unix)]
fn file_identity(file: &impl std::os::fd::AsFd) -> io::Result<FileIdentity> {
    let stat = rustix::fs::fstat(file)?;
    Ok(FileIdentity(stat.st_dev as u64, stat.st_ino as u64))
}

#[cfg(windows)]
fn file_identity(file: &impl std::os::windows::io::AsRawHandle) -> io::Result<FileIdentity> {
    use windows_sys::Win32::Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle};
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let index = u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow);
    Ok(FileIdentity(u64::from(info.dwVolumeSerialNumber), index))
}

fn path_identity(path: &Path) -> io::Result<Option<FileIdentity>> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => metadata,
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(Some(FileIdentity(metadata.dev(), metadata.ino())))
    }
    #[cfg(windows)]
    {
        let _ = metadata;
        file_identity(&std::fs::File::open(path)?).map(Some)
    }
}

async fn verify_prefix(file: File, offset: u64, prefix: &str) -> Result<(), FileError> {
    if file.metadata().await.map_err(|_| FileError::SaveFailed)?.len() != offset {
        return Err(FileError::UnknownTask);
    }
    let digest = file_transfer::source_digest(&mut NativeSource::new(file, offset), offset)
        .await.map_err(|_| FileError::SaveFailed)?;
    if digest != prefix {
        return Err(FileError::UnknownTask);
    }
    Ok(())
}

async fn reopen_prefix(file: File, offset: u64, prefix: &str) -> Result<(File, Sha256), FileError> {
    let length = file.metadata().await.map_err(|_| FileError::SaveFailed)?.len();
    if length < offset {
        return Err(FileError::UnknownTask);
    }
    let mut source = NativeSource::new(file, length);
    let hash = file_transfer::source_hash(&mut source, offset).await.map_err(|_| FileError::SaveFailed)?;
    if hex::encode(hash.clone().finalize()) != prefix {
        return Err(FileError::UnknownTask);
    }
    if length > offset {
        source.file.set_len(offset).await.map_err(|_| FileError::SaveFailed)?;
    }
    Ok((source.file, hash))
}

struct NativeSink {
    file: Option<File>,
    cursor: Option<u64>,
    identity: FileIdentity,
    directory: PathBuf,
    temporary: Option<PathBuf>,
    basename: String,
    max_name: usize,
    saved: Option<PathBuf>,
    retained: bool,
}
impl NativeSink {
    async fn new(directory: &Path, offer: &FileOffer) -> Result<Self, FileError> {
        if !native_basename(&offer.name) {
            return Err(FileError::SaveFailed);
        }
        let temporary =
            directory.join(format!(".miopunch-{:032x}.partial", rand::random::<u128>()));
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let file = options
            .open(&temporary)
            .await
            .map_err(|_| FileError::SaveFailed)?;
        let identity = match file_identity(&file) {
            Ok(identity) => identity,
            Err(_) => {
                drop(file.into_std().await);
                let _ = std::fs::remove_file(&temporary);
                return Err(FileError::SaveFailed);
            }
        };
        let max_name = native_name_limit(&file);
        let mut sink = Self {
            file: Some(file),
            cursor: None,
            identity,
            directory: directory.to_owned(),
            temporary: Some(temporary),
            basename: offer.name.clone(),
            max_name: 0,
            saved: None,
            retained: false,
        };
        match max_name {
            Ok(limit) if NATIVE_NAME_UNITS.len(&offer.name) <= limit => sink.max_name = limit,
            _ => {
                sink.abort().await?;
                return Err(FileError::SaveFailed);
            }
        }
        Ok(sink)
    }

    async fn reopen(path: PathBuf, identity: FileIdentity, checkpoint: &ReceiveCheckpoint) -> Result<(Self, Sha256), FileError> {
        if path_identity(&path).map_err(|_| FileError::SaveFailed)? != Some(identity) {
            return Err(FileError::UnknownTask);
        }
        let file = File::options().read(true).write(true).open(&path).await.map_err(|_| FileError::SaveFailed)?;
        if file_identity(&file).map_err(|_| FileError::SaveFailed)? != identity {
            return Err(FileError::UnknownTask);
        }
        let (file, hash) = reopen_prefix(file, checkpoint.offset, &checkpoint.prefix).await?;
        let directory = path.parent().ok_or(FileError::SaveFailed)?.to_owned();
        let max_name = native_name_limit(&file).map_err(|_| FileError::SaveFailed)?;
        Ok((Self {
            file: Some(file), cursor: None, identity, directory, temporary: Some(path),
            basename: checkpoint.identity.offer.name.clone(), max_name, saved: None, retained: true,
        }, hash))
    }

    async fn durable_checkpoint(&mut self, offset: u64) -> Result<journal::Location, FileError> {
        let file = self.file.as_mut().ok_or(FileError::SaveFailed)?;
        file.flush().await.map_err(|_| FileError::SaveFailed)?;
        let path = self.temporary.as_ref().ok_or(FileError::UnknownTask)?;
        let length = file.metadata().await.map_err(|_| FileError::SaveFailed)?.len();
        if path_identity(path).map_err(|_| FileError::SaveFailed)? != Some(self.identity) || length < offset {
            return Err(FileError::UnknownTask);
        }
        if length > offset {
            file.set_len(offset).await.map_err(|_| FileError::SaveFailed)?;
        }
        file.sync_all().await.map_err(|_| FileError::SaveFailed)?;
        if !self.retained {
            crate::native_files::sync_directory(&self.directory).map_err(|_| FileError::SaveFailed)?;
        }
        Ok(journal::Location::File { path: journal::StoredPath(path.clone()), identity: self.identity })
    }

    fn remove_partial(&mut self) -> io::Result<()> {
        if let Some(path) = &self.temporary {
            if path_identity(path)? != Some(self.identity) {
                self.temporary = None;
                return Ok(());
            }
            match std::fs::remove_file(path) {
                Ok(()) => (),
                Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                Err(error) => return Err(error),
            }
            self.temporary = None;
        }
        Ok(())
    }

    async fn abort(&mut self) -> Result<(), FileError> {
        if let Some(file) = self.file.take() {
            // Join a cancelled Tokio filesystem operation before closing its
            // Windows handle and deleting the private partial.
            drop(file.into_std().await);
        }
        self.remove_partial().map_err(|_| FileError::SaveFailed)
    }

    fn location(&self) -> Result<journal::Location, FileError> {
        let path = self.temporary.clone().ok_or(FileError::UnknownTask)?;
        Ok(journal::Location::File { path: journal::StoredPath(path), identity: self.identity })
    }

    async fn save_with(&mut self, before: impl FnMut(&Path) -> Result<(), FileError> + Send) -> Result<String, FileError> {
        // Keep ownership through cancellable flushes. Publication below is
        // synchronous and uses the same held file identity throughout.
        let file = self.file.as_mut().ok_or(FileError::SaveFailed)?;
        file.flush().await.map_err(|_| FileError::SaveFailed)?;
        file.sync_all().await.map_err(|_| FileError::SaveFailed)?;
        drop(self.file.take());
        self.publish(before)
    }

    fn publish(&mut self, mut before: impl FnMut(&Path) -> Result<(), FileError>) -> Result<String, FileError> {
        let temporary = self.temporary.as_ref().ok_or(FileError::SaveFailed)?;
        if path_identity(temporary).map_err(|_| FileError::SaveFailed)? != Some(self.identity) {
            return Err(FileError::SaveFailed);
        }
        let mut published = None;
        for name in file_transfer::saved_names(&self.basename, self.max_name, NATIVE_NAME_UNITS) {
            let destination = self.directory.join(&name);
            match std::fs::symlink_metadata(&destination) {
                Ok(_) => continue,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {},
                Err(_) => return Err(FileError::SaveFailed),
            }
            before(&destination)?;
            match crate::native_files::publish_file(temporary, &destination) {
                Ok(()) => {
                    #[cfg(feature = "nat-lab-test-hooks")]
                    journal::commit_fence("published", &name);
                    published = Some((name, destination));
                    break;
                }
                Err(error) if name_occupied(&error, &destination) => continue,
                Err(_) => return Err(FileError::SaveFailed),
            }
        }
        let (name, destination) = published.ok_or(FileError::SaveFailed)?;
        if path_identity(&destination).map_err(|_| FileError::SaveFailed)? != Some(self.identity) {
            return Err(FileError::SaveFailed);
        }
        // Windows and Android moved the owned path; Linux retained its link.
        #[cfg(any(windows, target_os = "android"))]
        {
            self.temporary = None;
        }
        if self
            .remove_partial()
            .and_then(|()| crate::native_files::sync_directory(&self.directory))
            .is_err()
        {
            let _ = std::fs::remove_file(&destination);
            return Err(FileError::SaveFailed);
        }
        self.saved = Some(destination);
        Ok(name)
    }
}

#[cfg(windows)]
const NATIVE_NAME_UNITS: NameUnits = NameUnits::Utf16;
#[cfg(not(windows))]
const NATIVE_NAME_UNITS: NameUnits = NameUnits::Bytes;

fn native_basename(name: &str) -> bool {
    #[cfg(windows)]
    {
        // Win32 also reserves the device portion of names that have extensions.
        let device = name
            .split('.')
            .next()
            .unwrap_or(name)
            .trim_end_matches(' ')
            .to_ascii_uppercase();
        if name.ends_with(['.', ' '])
            || name.contains(['<', '>', '"', '|', '?', '*'])
            || matches!(
                device.as_str(),
                "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
            )
            || device
                .strip_prefix("COM")
                .or_else(|| device.strip_prefix("LPT"))
                .is_some_and(|port| {
                    matches!(
                        port,
                        "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                    )
                })
        {
            return false;
        }
    }
    file_transfer::is_basename(name)
}

#[cfg(unix)]
fn native_name_limit(file: &impl std::os::fd::AsFd) -> io::Result<usize> {
    Ok((rustix::fs::fstatvfs(file)?.f_namemax as usize).min(file_transfer::MAX_BASENAME))
}

#[cfg(windows)]
fn native_name_limit(file: &impl std::os::windows::io::AsRawHandle) -> io::Result<usize> {
    use std::{os::windows::io::AsRawHandle, ptr::null_mut};
    use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationByHandleW;
    let mut limit = 0;
    // The file handle is live, and only the component limit is requested.
    let result = unsafe {
        GetVolumeInformationByHandleW(
            file.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            &mut limit,
            null_mut(),
            null_mut(),
            0,
        )
    };
    if result == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((limit as usize).min(file_transfer::MAX_BASENAME))
}

fn name_occupied(error: &io::Error, path: &Path) -> bool {
    #[cfg(windows)]
    if error.kind() == io::ErrorKind::PermissionDenied {
        // MoveFileExW can report AccessDenied when the target is a directory.
        return std::fs::symlink_metadata(path)
            .is_ok_and(|metadata| metadata.is_dir() || metadata.file_type().is_symlink());
    }
    #[cfg(not(windows))]
    let _ = path;
    error.kind() == io::ErrorKind::AlreadyExists
}

impl FileSink for NativeSink {
    fn write(&mut self, offset: u64, bytes: Vec<u8>) -> FileFuture<'_, ()> {
        Box::pin(async move {
            let file = self.file.as_mut().ok_or(FileError::SaveFailed)?;
            if self.cursor != Some(offset) {
                self.cursor = None;
                file.seek(io::SeekFrom::Start(offset))
                    .await
                    .map_err(|_| FileError::SaveFailed)?;
            }
            if file.write_all(&bytes).await.is_err() {
                self.cursor = None;
                return Err(FileError::SaveFailed);
            }
            self.cursor = Some(offset + bytes.len() as u64);
            Ok(())
        })
    }
    fn checkpoint(&mut self, offset: u64) -> FileFuture<'_, ()> {
        Box::pin(async move {
            let file = self.file.as_mut().ok_or(FileError::SaveFailed)?;
            file.flush().await.map_err(|_| FileError::SaveFailed)?;
            let path = self.temporary.as_ref().ok_or(FileError::UnknownTask)?;
            if path_identity(path).map_err(|_| FileError::SaveFailed)? != Some(self.identity)
                || file.metadata().await.map_err(|_| FileError::SaveFailed)?.len() != offset
            {
                return Err(FileError::UnknownTask);
            }
            Ok(())
        })
    }
    fn resume<'a>(&'a mut self, offset: u64, prefix: &'a str) -> FileFuture<'a, ()> {
        Box::pin(async move {
            let path = self.temporary.as_ref().ok_or(FileError::UnknownTask)?;
            if path_identity(path).map_err(|_| FileError::SaveFailed)? != Some(self.identity) {
                return Err(FileError::UnknownTask);
            }
            let file = File::open(path).await.map_err(|_| FileError::SaveFailed)?;
            if file_identity(&file).map_err(|_| FileError::SaveFailed)? != self.identity {
                return Err(FileError::UnknownTask);
            }
            verify_prefix(file, offset, prefix).await
        })
    }
    fn save(&mut self) -> FileFuture<'_, String> {
        Box::pin(self.save_with(|_| Ok(())))
    }
    fn local_path(&self) -> Option<&Path> {
        self.saved.as_deref()
    }
    fn partial_path(&self) -> Option<PathBuf> {
        self.temporary.clone()
    }
    fn discard(&mut self) -> FileFuture<'_, ()> {
        Box::pin(self.abort())
    }
}
impl Drop for NativeSink {
    fn drop(&mut self) {
        self.file.take();
        if !self.retained {
            let _ = self.remove_partial();
        }
    }
}

enum ReceiveAdapter {
    File(NativeSink),
    Directory(TreeSink),
}
struct ReceiveSink {
    task: String,
    journal: journal::Journal,
    adapter: ReceiveAdapter,
}
impl ReceiveSink {
    fn sink(&mut self) -> &mut (dyn FileSink + Send) {
        match &mut self.adapter {
            ReceiveAdapter::File(s) => s,
            ReceiveAdapter::Directory(s) => s,
        }
    }
}
impl FileSink for ReceiveSink {
    fn begin_entry(&mut self, entry: &file_transfer::TreeEntry) -> Result<(), FileError> {
        self.sink().begin_entry(entry)
    }
    fn finish_entry(&mut self) -> FileFuture<'_, ()> {
        self.sink().finish_entry()
    }
    fn write(&mut self, offset: u64, bytes: Vec<u8>) -> FileFuture<'_, ()> {
        self.sink().write(offset, bytes)
    }
    fn checkpoint(&mut self, offset: u64) -> FileFuture<'_, ()> {
        self.sink().checkpoint(offset)
    }
    fn resume<'a>(&'a mut self, offset: u64, prefix: &'a str) -> FileFuture<'a, ()> {
        self.sink().resume(offset, prefix)
    }
    fn persist<'a>(&'a mut self, checkpoint: &'a ReceiveCheckpoint) -> FileFuture<'a, ()> {
        Box::pin(async move {
            let offset = checkpoint.file_offset();
            let location = match &mut self.adapter {
                ReceiveAdapter::File(sink) => sink.durable_checkpoint(offset).await?,
                ReceiveAdapter::Directory(sink) => sink.durable_checkpoint(offset).await?,
            };
            self.journal.write(journal::Record::Receive { checkpoint: checkpoint.clone(), location })?;
            match &mut self.adapter {
                ReceiveAdapter::File(sink) => sink.retained = true,
                ReceiveAdapter::Directory(sink) => sink.retain(),
            }
            Ok(())
        })
    }
    fn persist_receipt<'a>(&'a mut self, checkpoint: &'a ReceiveCheckpoint, receipt: &'a FileReceipt) -> FileFuture<'a, ()> {
        Box::pin(async move {
            let location = journal::StoredPath(self.local_path().ok_or(FileError::SaveFailed)?.to_owned());
            self.journal.write(journal::Record::Saved { identity: checkpoint.identity.clone(), receipt: receipt.clone(), location })
        })
    }
    fn save_checkpoint<'a>(&'a mut self, checkpoint: &'a ReceiveCheckpoint) -> FileFuture<'a, String> {
        Box::pin(async move {
            let journal = &self.journal;
            match &mut self.adapter {
                ReceiveAdapter::File(sink) => {
                    let location = sink.location()?;
                    sink.save_with(|destination| journal.before_publish(checkpoint, location.clone(), destination)).await
                }
                ReceiveAdapter::Directory(sink) => {
                    let location = sink.location()?;
                    sink.publish(|destination| journal.before_publish(checkpoint, location.clone(), destination))
                }
            }
        })
    }
    fn save(&mut self) -> FileFuture<'_, String> {
        self.sink().save()
    }
    fn discard(&mut self) -> FileFuture<'_, ()> {
        Box::pin(async move {
            self.sink().discard().await?;
            self.journal.remove(&self.task)
        })
    }
    fn local_path(&self) -> Option<&Path> {
        match &self.adapter {
            ReceiveAdapter::File(s) => s.local_path(),
            ReceiveAdapter::Directory(s) => s.local_path(),
        }
    }
    fn partial_path(&self) -> Option<PathBuf> {
        match &self.adapter {
            ReceiveAdapter::File(s) => s.partial_path(),
            ReceiveAdapter::Directory(s) => s.partial_path(),
        }
    }
}

type Partial = Arc<tokio::sync::Mutex<PartialFile<ReceiveSink>>>;

#[derive(Clone)]
pub(crate) enum ReceiveDirectory {
    Fixed(PathBuf),
    #[cfg(windows)]
    Downloads,
}

impl ReceiveDirectory {
    fn resolve(&self) -> Result<PathBuf, FileError> {
        match self {
            Self::Fixed(path) => Ok(path.clone()),
            #[cfg(windows)]
            Self::Downloads => crate::native_files::system_downloads_directory()
                .and_then(std::fs::canonicalize)
                .map_err(|_| FileError::SaveFailed),
        }
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct DragEntry {
    // IDs are the one-based index; zero refers to the root.
    pub parent: usize,
    pub name: String,
    // None represents a directory, including empty directories.
    pub size: Option<u64>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct DragFile {
    pub id: String,
    pub name: String,
    pub size: u64,
    pub tree_entries: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<Vec<DragEntry>>,
}

impl DragFile {
    pub fn valid(&self) -> bool {
        file_transfer::is_lowercase_hex(&self.id, 32)
            && file_transfer::is_basename(&self.name)
            && self.name.encode_utf16().count() <= file_transfer::MAX_BASENAME
            && self.preview.as_ref().is_none_or(|entries| {
                self.tree_entries == Some(entries.len() as u64)
                    && entries.iter().enumerate().all(|(index, entry)| {
                        file_transfer::is_basename(&entry.name)
                            && entry.name.encode_utf16().count() <= file_transfer::MAX_BASENAME
                            && entry.parent <= index
                            && (entry.parent == 0 || entries[entry.parent - 1].size.is_none())
                    })
            })
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct DragSelection {
    pub items: Vec<DragFile>,
}

impl DragSelection {
    // The first task ID also identifies this one-shot release on the input stream.
    #[cfg(any(windows, test))]
    pub fn id(&self) -> &str {
        &self.items[0].id
    }

    pub fn valid(&self) -> bool {
        let mut ids = BTreeSet::new();
        !self.items.is_empty()
            && self
                .items
                .iter()
                .all(|item| item.valid() && ids.insert(&item.id))
    }
}

struct SelectedDestination {
    peer: String,
    selection: DragSelection,
    directory: PathBuf,
    cancel: tokio_util::sync::CancellationToken,
}

/// Retained by the interactive receiver until the source reports its transfer
/// result, or the control operation is cancelled. Once prepared, the partial
/// owns the directory across reconnects on the Files service.
#[cfg(any(windows, test))]
pub(crate) struct DestinationBinding {
    files: Arc<NativeFiles>,
    target: Arc<SelectedDestination>,
}

#[cfg(any(windows, test))]
impl DestinationBinding {
    pub async fn cancelled(&self) {
        self.target.cancel.cancelled().await;
    }
}

#[cfg(any(windows, test))]
impl Drop for DestinationBinding {
    fn drop(&mut self) {
        let mut targets = self.files.destinations.lock().unwrap();
        if targets
            .get(self.target.selection.id())
            .is_some_and(|target| Arc::ptr_eq(target, &self.target))
        {
            targets.remove(self.target.selection.id());
        }
    }
}

impl<S: FileSource + Send> FileUpload for Outgoing<S> {
    fn transfer<'a>(
        &'a mut self,
        mut stream: file_transfer::FileStream,
        offer: &'a FileOffer,
        progress: &'a mut SendProgress<'_>,
    ) -> FileFuture<'a, FileReceipt, SendError> {
        Box::pin(async move {
            match self {
                Outgoing::File(file) => {
                    file_transfer::transfer_file(&mut stream, offer, file, progress).await
                }
                Outgoing::Directory(tree) => tree.send(stream, offer, progress).await,
            }
        })
    }
}

type OwnedSource = Outgoing<Box<dyn FileSource + Send>>;

struct RetainedSend {
    original: journal::Source,
    offer: FileOffer,
    source: Option<OwnedSource>,
    commit_possible: bool,
}

fn owned_source(source: Outgoing<impl FileSource + Send + 'static>) -> OwnedSource {
    match source {
        Outgoing::File(source) => Outgoing::File(Box::new(source)),
        Outgoing::Directory(tree) => Outgoing::Directory(tree),
    }
}

pub(crate) struct NativeFiles {
    gate: crate::admission_gate::AdmissionGate,
    local_invitation: Option<Hash>,
    access: Mutex<Option<crate::service_policy::ServiceAccess>>,
    directory: Mutex<Option<ReceiveDirectory>>,
    clipboard_reads: Mutex<CancellationToken>,
    destinations: Mutex<BTreeMap<String, Arc<SelectedDestination>>>,
    partials: tokio::sync::Mutex<BTreeMap<String, Partial>>,
    preparing: Mutex<usize>,
    preparing_done: tokio::sync::Notify,
    pub tasks: FileTasks,
    shares: share::FileShares,
    jobs: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    generation: AtomicU64,
    dials: PeerDials,
    channel_budget: Arc<ChannelContext>,
    paused_sends: Mutex<BTreeMap<String, RetainedSend>>,
    channels: Arc<FileChannels<ServiceTransport>>,
    receivers: Mutex<BTreeMap<(usize, Option<u64>), ServiceTransport>>,
    stopped: AtomicBool,
    journal: journal::Journal,
}

pub(crate) struct FileOwner(pub Arc<NativeFiles>);
impl Drop for FileOwner {
    fn drop(&mut self) {
        self.0.stopped.store(true, Ordering::Release);
        self.0.deactivate();
        self.0.tasks.stop_all(false, FileError::Interrupted);
        self.0.close_receivers(FileError::Interrupted);
    }
}

struct PrepareGuard<'a> {
    count: &'a Mutex<usize>,
    done: &'a tokio::sync::Notify,
}

impl<'a> PrepareGuard<'a> {
    fn enter(count: &'a Mutex<usize>, done: &'a tokio::sync::Notify) -> Self {
        *count.lock().unwrap() += 1;
        Self { count, done }
    }
}

impl Drop for PrepareGuard<'_> {
    fn drop(&mut self) {
        let notify = {
            let mut count = self.count.lock().unwrap();
            *count -= 1;
            *count == 0
        };
        if notify {
            self.done.notify_waiters();
        }
    }
}

struct ReceiveOwner {
    service: Arc<NativeFiles>,
    connection: (usize, Option<u64>),
}

impl Drop for ReceiveOwner {
    fn drop(&mut self) {
        self.service
            .receivers
            .lock()
            .unwrap()
            .remove(&self.connection);
    }
}

impl NativeFiles {
    pub fn open(
        gate: crate::admission_gate::AdmissionGate,
        channel_budget: Arc<ChannelContext>,
        profile: &Path,
        local_invitation: Option<Hash>,
    ) -> io::Result<Self> {
        let journal = journal::Journal::open(profile)?;
        let tasks = FileTasks::default();
        let mut paused_sends = BTreeMap::new();
        for record in journal.records() {
            let (path, source_required) = match &record {
                journal::Record::Send { checkpoint, source, .. } => {
                    let identity = &checkpoint.identity;
                    paused_sends.insert(identity.offer.id.clone(), RetainedSend {
                        original: source.clone(), offer: identity.offer.clone(), source: None,
                        commit_possible: checkpoint.commit_possible,
                    });
                    (None, source.path.is_none())
                }
                journal::Record::Receive { location, .. } => (Some(location.path().to_owned()), false),
                journal::Record::Saved { location, .. } => (Some(location.0.clone()), false),
                journal::Record::Cleared { staging: Some((_, location)), .. } =>
                    (Some(location.path().to_owned()), false),
                journal::Record::Cleared { staging: None, .. } => continue,
                journal::Record::Publishing { .. } => unreachable!("resolved native save intent"),
            };
            tasks.restore(&record, path, source_required).map_err(io::Error::other)?;
        }
        Ok(Self {
            gate,
            local_invitation,
            access: Mutex::new(None),
            directory: Mutex::new(None),
            clipboard_reads: Mutex::new(CancellationToken::new()),
            destinations: Default::default(),
            partials: Default::default(),
            preparing: Default::default(),
            preparing_done: Default::default(),
            tasks,
            shares: Default::default(),
            jobs: Default::default(),
            generation: Default::default(),
            dials: Default::default(),
            channel_budget,
            paused_sends: Mutex::new(paused_sends),
            channels: Default::default(),
            receivers: Default::default(),
            stopped: Default::default(),
            journal,
        })
    }
    pub fn update_access(self: &Arc<Self>, access: crate::service_policy::ServiceAccess) {
        {
            let mut slot = self.access.lock().unwrap();
            let incoming_version = (access.auth.headers().len(), access.ledger.records().len());
            if let Some(current) = slot.as_ref() {
                let current_version = (current.auth.headers().len(), current.ledger.records().len());
                if incoming_version.0 < current_version.0 || incoming_version.1 < current_version.1
                {
                    drop(slot);
                    self.enforce_access();
                    return;
                }
            }
            *slot = Some(access);
        }
        self.enforce_access();
    }
    fn member_pair(&self, peer: &str) -> bool {
        peer.parse().ok().is_some_and(|peer| {
            self.access
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|access| access.member(access.local) && access.member(peer))
        })
    }
    fn permits(&self, peer: &str, receive: bool) -> bool {
        peer.parse().ok().is_some_and(|peer| {
            self.access.lock().unwrap().as_ref().is_some_and(|access| {
                if receive {
                    access.can_receive(peer)
                } else {
                    access.can_send(peer)
                }
            })
        })
    }

    fn retained_receive_access(&self, target: &file_transfer::TaskIdentity) -> bool {
        target.peer.parse().is_ok_and(|peer| {
            self.access.lock().unwrap().as_ref().is_some_and(|access| {
                access.can_receive(peer) && match target.guest_grant {
                    Some(grant) => access.permits_file_guest(peer, grant),
                    None => access.member(access.local) && access.member(peer),
                }
            })
        })
    }

    fn permits_guest_files(&self, peer: &str, grant: Hash) -> bool {
        peer.parse().is_ok_and(|peer| {
            self.access.lock().unwrap().as_ref().is_some_and(|access| access.permits_file_guest(peer, grant))
        })
    }
    pub(crate) fn enforce_access(self: &Arc<Self>) {
        let access = self.access.lock().unwrap().clone();
        let Some(access) = access else { return };
        let mut peers: Vec<_> = access.auth.nodes().into_iter().map(|(id, _)| id).collect();
        peers.extend(
            access
                .ledger
                .guests()
                .into_iter()
                .filter_map(|guest| guest.guest),
        );
        let denied = peers
            .into_iter()
            .filter(|peer| !access.can_receive(*peer))
            .map(|id| *id.as_bytes())
            .collect();
        self.gate.update_file_policy(access.guest_pairs(), denied);
        self.channels.stop_receivers(FileError::AccessRevoked, |peer, purpose| {
            let peer = peer.to_string();
            match purpose {
                Purpose::Transfer => !self.permits(&peer, true),
                Purpose::CheckSender => !self.permits(&peer, false) || !self.member_pair(&peer),
            }
        });
        for connection in self.receivers.lock().unwrap().values() {
            if !connection.is_member() && !self.permits(&connection.remote_id().to_string(), true) {
                Self::abort_receiver(connection, FileError::AccessRevoked);
            }
        }
        for task in self.tasks.status() {
            if task.state.active() && (!self.permits(&task.peer, task.direction == "receive")
                || self.tasks.guest_grant(&task.id).is_some_and(|grant| !self.permits_guest_files(&task.peer, grant)))
            {
                let _ = self.stop_task(&task.id, FileError::AccessRevoked);
            }
        }
    }
    pub async fn enable(&self, setting: ReceiveDirectory) -> Result<(), FileError> {
        let generation = self.generation.load(Ordering::Acquire);
        if self.directory.lock().unwrap().is_some() {
            return Err(FileError::Busy);
        }
        let directory = setting.resolve()?;
        tokio::fs::create_dir_all(&directory)
            .await
            .map_err(|_| FileError::SaveFailed)?;
        let directory = tokio::fs::canonicalize(&directory)
            .await
            .map_err(|_| FileError::SaveFailed)?;
        if !directory.is_dir() {
            return Err(FileError::SaveFailed);
        }
        let mut active = self.directory.lock().unwrap();
        if active.is_some() || generation != self.generation.load(Ordering::Acquire) {
            return Err(FileError::Busy);
        }
        *active = Some(match setting {
            ReceiveDirectory::Fixed(_) => ReceiveDirectory::Fixed(directory),
            #[cfg(windows)]
            ReceiveDirectory::Downloads => ReceiveDirectory::Downloads,
        });
        self.generation.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    pub fn receive_directory(&self) -> Result<Option<PathBuf>, FileError> {
        let setting = self.directory.lock().unwrap().clone();
        setting.map(|directory| directory.resolve()).transpose()
    }

    pub fn set_receive_directory(&self, directory: PathBuf) {
        if let Some(active) = self.directory.lock().unwrap().as_mut() {
            *active = ReceiveDirectory::Fixed(directory);
        }
    }

    fn deactivate(&self) {
        let mut directory = self.directory.lock().unwrap();
        directory.take();
        std::mem::take(&mut *self.clipboard_reads.lock().unwrap()).cancel();
        for target in std::mem::take(&mut *self.destinations.lock().unwrap()).into_values() {
            target.cancel.cancel();
        }
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    fn abort_receiver(connection: &ServiceTransport, reason: FileError) {
        let code = file_transfer::stop_code(reason);
        let code = if connection.is_member() { channel::member_stop_code(code) } else { code };
        connection.abort(code, b"file receive stopped");
    }

    fn close_receivers(&self, reason: FileError) {
        self.channels.stop_receivers(reason, |_, _| true);
        // This also wakes network setup before a task/partial exists. Its
        // storage future remains owned and is joined; closing the transport
        // never aborts an in-flight filesystem operation.
        for connection in self.receivers.lock().unwrap().values() {
            Self::abort_receiver(connection, reason);
        }
    }

    pub async fn disable(&self) {
        self.deactivate();
        self.tasks.stop_all(true, FileError::ServiceDisabled);
        self.close_receivers(FileError::ServiceDisabled);
        // Wait for any in-flight disk `prepare()` operations (which drop the
        // `partials` lock across blocking I/O) to finish inserting or aborting
        // before snapshotting `partials`.
        loop {
            let notified = self.preparing_done.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if *self.preparing.lock().unwrap() == 0 {
                break;
            }
            notified.await;
        }
        let partials: Vec<_> = self
            .partials
            .lock()
            .await
            .iter()
            .map(|(id, partial)| (id.clone(), partial.clone()))
            .collect();
        for (id, partial) in partials {
            if self.tasks.status_for(&id).is_some_and(|task| task.state == file_transfer::FileState::Paused)
            {
                continue;
            }
            // Join any current write before returning the disabled state.
            // Dropping the last sink removes only this service's partial file.
            file_transfer::discard_partial(
                &mut *partial.lock().await,
                &self.tasks,
                self.tasks.stop_reason(&id),
            )
            .await;
            self.partials.lock().await.remove(&id);
        }
    }

    pub fn enabled(&self) -> bool {
        self.directory.lock().unwrap().is_some() && self.provider_declared_enabled()
    }

    /// Take the live Files authority for a clipboard body read. Deactivation
    /// invalidates the returned token before another enable can take effect.
    pub(crate) fn clipboard_read_authority(&self) -> Option<CancellationToken> {
        let directory = self.directory.lock().unwrap();
        (directory.is_some() && self.provider_declared_enabled())
            .then(|| self.clipboard_reads.lock().unwrap().clone())
    }

    fn provider_declared_enabled(&self) -> bool {
        self.access.lock().unwrap().as_ref().is_some_and(|access| {
            !access.member(access.local)
                || access
                    .ledger
                    .declaration(access.local, crate::service_policy::Service::Files)
                    .is_some_and(|declaration| declaration.capable && declaration.enabled)
        })
    }

    pub(crate) fn track_job(&self, job: tokio::task::JoinHandle<()>) {
        let mut jobs = self.jobs.lock().unwrap();
        jobs.retain(|job| !job.is_finished());
        jobs.push(job);
    }

    pub fn abandon(&self, id: &str) -> Result<(), FileError> {
        let removal = self.tasks.begin_removal(id, None, false)?;
        self.journal.remove(id)?;
        self.paused_sends.lock().unwrap().remove(id);
        self.shares.remove_task(id);
        removal.finish();
        Ok(())
    }

    pub async fn clear_receive(self: &Arc<Self>, id: &str, peer: Option<&str>) -> Result<(), FileError> {
        let (done, result) = tokio::sync::oneshot::channel();
        let service = self.clone();
        let id = id.to_owned();
        let peer = peer.map(str::to_owned);
        self.track_job(tokio::spawn(async move {
            let _ = done.send(service.remove_receive(&id, peer.as_deref()).await);
        }));
        result.await.map_err(|_| FileError::Interrupted)?
    }

    async fn remove_receive(&self, id: &str, peer: Option<&str>) -> Result<(), FileError> {
        let removal = self.tasks.begin_removal(id, peer, true)?;
        self.partials.lock().await.remove(id);
        let journal = self.journal.clone();
        let task = id.to_owned();
        // Keep the reservation until the filesystem and deletion intent settle.
        let outcome = tokio::task::spawn_blocking(move || journal.clear_partial(&task)).await
            .map_err(|_| FileError::SaveFailed)?;
        if let Err(reason) = outcome {
            self.tasks.update(id, |status| status.error = Some(reason));
            return Err(reason);
        }
        removal.finish();
        Ok(())
    }

    pub(crate) async fn reconcile_receives(self: &Arc<Self>, resources: &Arc<ResourceEndpoint>) {
        use futures_util::{StreamExt, stream};
        let tasks = self.tasks.paused_receives().into_iter().map(|task| (task, false))
            .chain(self.journal.cleared_tasks().into_iter().map(|task| (task, true)));
        stream::iter(tasks).for_each_concurrent(ACTIVE_TASKS, |(original, cleared)| async move {
            let Ok(target) = original.peer.parse() else { return };
            if !self.retained_receive_access(&original) {
                return;
            }
            let task = &original.offer.id;
            if file_transfer::sender_released(&original, Duration::from_secs(8), |deadline| {
                self.open_file_for(resources.clone(), EndpointAddr::new(target), deadline,
                    Purpose::CheckSender, FileScope::Original(original.guest_grant))
            }).await && self.retained_receive_access(&original)
            {
                if cleared || self.clear_receive(task, Some(&original.peer)).await.is_ok() {
                    let _ = self.journal.forget_cleared(task);
                }
            }
        }).await;
    }

    pub fn cancel(self: &Arc<Self>, id: &str) -> Result<bool, FileError> {
        self.stop_task(id, FileError::Cancelled)
    }

    fn stop_task(self: &Arc<Self>, id: &str, reason: FileError) -> Result<bool, FileError> {
        let requested = self.tasks.stop(id, reason)?;
        if requested
            && self
                .tasks
                .status_for(id)
                .is_some_and(|status| status.direction == "receive")
        {
            let service = self.clone();
            let id = id.to_owned();
            self.track_job(tokio::spawn(async move {
                let partial = service.partials.lock().await.get(&id).cloned();
                if let Some(partial) = partial {
                    file_transfer::discard_partial(
                        &mut *partial.lock().await,
                        &service.tasks,
                        reason,
                    )
                    .await;
                    service.partials.lock().await.remove(&id);
                }
            }));
        }
        Ok(requested)
    }

    pub(crate) async fn expire_partials(&self) {
        let expired: Vec<_> = self
            .partials
            .lock()
            .await
            .keys()
            .filter(|id| self.tasks.expired(id))
            .cloned()
            .collect();
        for id in expired {
            let partial = self.partials.lock().await.get(&id).cloned();
            if let Some(partial) = partial {
                let mut partial = partial.lock().await;
                if self.tasks.expired(&id) {
                    file_transfer::discard_partial(
                        &mut *partial,
                        &self.tasks,
                        FileError::Interrupted,
                    )
                    .await;
                    self.partials.lock().await.remove(&id);
                }
            }
        }
    }

    #[cfg(any(windows, test))]
    pub(crate) fn accepts_desktop_drop(&self, peer: &str) -> bool {
        self.enabled() && self.permits(peer, true) && self.member_pair(peer)
    }

    #[cfg(any(windows, test))]
    pub(crate) fn bind_destination(
        self: &Arc<Self>,
        peer: &str,
        selection: &DragSelection,
        directory: PathBuf,
    ) -> Result<DestinationBinding, FileError> {
        let directory_setting = self.directory.lock().unwrap();
        if directory_setting.is_none() || !self.permits(peer, true) || !self.member_pair(peer) {
            return Err(FileError::Rejected);
        }
        if !selection.valid() || !directory.is_absolute() || !directory.is_dir() {
            return Err(FileError::InvalidFile);
        }
        let mut destinations = self.destinations.lock().unwrap();
        let ids: BTreeSet<_> = selection.items.iter().map(|item| &item.id).collect();
        if destinations.len() >= ACTIVE_TASKS
            || destinations.values().any(|binding| {
                binding
                    .selection
                    .items
                    .iter()
                    .any(|item| ids.contains(&item.id))
            })
        {
            return Err(FileError::Busy);
        }
        let target = Arc::new(SelectedDestination {
            peer: peer.to_owned(),
            selection: selection.clone(),
            directory,
            cancel: Default::default(),
        });
        destinations.insert(selection.id().to_owned(), target.clone());
        Ok(DestinationBinding {
            files: self.clone(),
            target,
        })
    }

    pub fn start_file(
        self: &Arc<Self>,
        resources: Arc<ResourceEndpoint>,
        address: EndpointAddr,
        name: String,
        size: u64,
        source: impl FileSource + Send + 'static,
        path: Option<PathBuf>,
    ) -> Result<String, FileError> {
        let task = Self::send_task(&address.id.to_string(), name, size);
        let id = task.id.clone();
        let cancel = self.begin_send(&task)?;
        let service = self.clone();
        let job = tokio::spawn(async move {
            let result = service
                .send_registered(
                    resources,
                    journal::Source { address, path: path.map(journal::StoredPath) },
                    &task,
                    Outgoing::File(source),
                    cancel,
                    false,
                )
                .await;
            service.tasks.finish(&task.id, &result);
        });
        self.track_job(job);
        Ok(id)
    }

    fn send_task(peer: &str, name: String, size: u64) -> FileTaskStatus {
        FileTaskStatus::new(Self::new_task_id(), "send", peer.into(), name, size)
    }

    fn new_task_id() -> String {
        hex::encode(rand::random::<[u8; 16]>())
    }

    fn check_send(&self, peer: &str) -> Result<(), FileError> {
        if self.stopped.load(Ordering::Acquire) {
            return Err(FileError::ServiceDisabled);
        }
        if !self.permits(peer, false) {
            return Err(FileError::Rejected);
        }
        Ok(())
    }

    fn begin_send(
        &self,
        task: &FileTaskStatus,
    ) -> Result<tokio_util::sync::CancellationToken, FileError> {
        self.check_send(&task.peer)?;
        let cancel = self.tasks.begin(task.clone())?;
        if self.stopped.load(Ordering::Acquire) {
            self.tasks.stop(&task.id, FileError::ServiceDisabled)?;
        }
        Ok(cancel)
    }

    async fn send_registered(
        self: &Arc<Self>,
        resources: Arc<ResourceEndpoint>,
        original: journal::Source,
        task: &FileTaskStatus,
        source: Outgoing<impl FileSource + Send + 'static>,
        cancel: tokio_util::sync::CancellationToken,
        selected_destination: bool,
    ) -> Result<FileReceipt, FileError> {
        let mut source = owned_source(source);
        let work = async {
            let offer = self.prepare_offer(task, &mut source, selected_destination).await?;
            Ok(RetainedSend { original, offer, source: Some(source), commit_possible: false })
        };
        tokio::select! { biased;
            _ = cancel.cancelled() => Err(self.tasks.stop_reason(&task.id)),
            result = work => self.send_prepared(resources, result?, cancel, false).await,
        }
    }

    async fn prepare_offer(
        &self,
        task: &FileTaskStatus,
        source: &mut OwnedSource,
        selected_destination: bool,
    ) -> Result<FileOffer, FileError> {
        let (tree_entries, sha256) = match source {
            Outgoing::File(file) => (None, file_transfer::source_digest(file, task.size).await?),
            Outgoing::Directory(tree) => {
                if !self.member_pair(&task.peer) {
                    return Err(FileError::Rejected);
                }
                (Some(tree.count()), tree.prepare().await?)
            }
        };
        Ok(FileOffer {
            selected_destination,
            tree_entries,
            id: task.id.clone(),
            name: task.name.clone(),
            size: task.size,
            sha256,
        })
    }

    async fn send_prepared(
        self: &Arc<Self>,
        resources: Arc<ResourceEndpoint>,
        mut retained: RetainedSend,
        cancel: tokio_util::sync::CancellationToken,
        resume: bool,
    ) -> Result<FileReceipt, FileError> {
        let id = retained.offer.id.clone();
        let journal = journal::Sending {
            journal: &self.journal, source: &retained.original, durable: AtomicBool::new(resume),
            commit_possible: AtomicBool::new(retained.commit_possible),
        };
        let mut result = {
            let work = file_transfer::run_send(
                &self.tasks,
                &retained.offer,
                crate::connection_budget::DEFAULT,
                resume,
                |deadline| {
                    let service = self.clone();
                    let resources = resources.clone();
                    let address = retained.original.address.clone();
                    let scope = self.tasks.send_scope(&id);
                    async move { service.open_file_for(resources, address, deadline, Purpose::Transfer, scope).await }
                },
                retained.source.as_mut().expect("checked upload source"),
                Some(&journal),
            );
            tokio::select! { biased;
                _ = cancel.cancelled() => Err(self.tasks.stop_reason(&id)),
                result = work => result,
            }
        };
        retained.commit_possible = journal.commit_possible.load(Ordering::Acquire);
        match self.tasks.after_send(&retained.offer, self.stopped.load(Ordering::Acquire),
            journal.durable.load(Ordering::Acquire), retained.commit_possible, &mut result)?
        {
            file_transfer::AfterSend::Keep(checkpoint) => {
                if let Some(checkpoint) = checkpoint {
                    self.journal.write(journal::Record::Send { checkpoint, source: retained.original.clone() })?;
                }
                self.paused_sends.lock().unwrap().insert(id, retained);
            }
            file_transfer::AfterSend::Remove => self.journal.remove(&id)?,
            file_transfer::AfterSend::Untracked => {},
        }
        result
    }

    pub fn continue_send(
        self: &Arc<Self>,
        resources: Arc<ResourceEndpoint>,
        id: &str,
        replacement: Option<PathBuf>,
        check_only: bool,
    ) -> Result<(), FileError> {
        let status = self.tasks.status_for(id).ok_or(FileError::UnknownTask)?;
        self.check_send(&status.peer)?;
        let (mut retained, cancel) = {
            let mut paused = self.paused_sends.lock().unwrap();
            if !paused.contains_key(id) {
                return Err(FileError::UnknownTask);
            }
            let cancel = self.tasks.begin_resume(id)?;
            let task = paused.remove(id).expect("owned paused file source");
            (task, cancel)
        };
        if let Some(current) = self.tasks.status_for(id) {
            self.shares.update_task(current);
        }
        let service = self.clone();
        self.track_job(tokio::spawn(async move {
            let id = status.id.clone();
            {
                let check = file_transfer::check_saved_before_resume(&retained.offer, crate::connection_budget::DEFAULT,
                    |deadline| service.open_file_for(resources.clone(), retained.original.address.clone(),
                        deadline, Purpose::Transfer, service.tasks.send_scope(&id)));
                let outcome = tokio::select! { biased;
                    _ = cancel.cancelled() => file_transfer::ContinueFrom::Unconfirmed,
                    outcome = check => outcome,
                };
                match outcome {
                    file_transfer::ContinueFrom::Settled(result) => {
                        let result = service.journal.remove(&id).and(result);
                        if let Some(status) = service.tasks.finish_with(&id, &result, FileTaskStatus::clone) {
                            service.shares.update_task(status);
                        }
                        return;
                    }
                    file_transfer::ContinueFrom::RestartRequired => {
                        service.tasks.update(&id, |task| {
                            task.error = Some(FileError::RestartRequired);
                            task.can_check_saved = false;
                        });
                        service.paused_sends.lock().unwrap().insert(id.clone(), retained);
                        if let Some(status) = service.tasks.finish_with(&id, &Err(FileError::Paused), FileTaskStatus::clone) {
                            service.shares.update_task(status);
                        }
                        return;
                    }
                    file_transfer::ContinueFrom::Unconfirmed
                        if cancel.is_cancelled() && !service.stopped.load(Ordering::Acquire) =>
                    {
                        let reason = service.tasks.stop_reason(&id);
                        let result = service.journal.remove(&id).and(Err(reason));
                        if let Some(status) = service.tasks.finish_with(&id, &result, FileTaskStatus::clone) {
                            service.shares.update_task(status);
                        }
                        return;
                    }
                    file_transfer::ContinueFrom::Unconfirmed if retained.commit_possible || check_only => {
                        service.tasks.update(&id, |task| task.error = Some(FileError::ResultUnconfirmed));
                        service.paused_sends.lock().unwrap().insert(id.clone(), retained);
                        if let Some(status) = service.tasks.finish_with(&id, &Err(FileError::Paused), FileTaskStatus::clone) {
                            service.shares.update_task(status);
                        }
                        return;
                    }
                    file_transfer::ContinueFrom::Partial => {
                        retained.commit_possible = false;
                        service.tasks.update(&id, |task| task.can_check_saved = false);
                        if check_only {
                            service.paused_sends.lock().unwrap().insert(id.clone(), retained);
                            if let Some(status) = service.tasks.finish_with(&id, &Err(FileError::Paused), FileTaskStatus::clone) {
                                service.shares.update_task(status);
                            }
                            return;
                        }
                    }
                    file_transfer::ContinueFrom::Unconfirmed => {},
                }
            }
            let checked = async {
                let path = match (replacement, retained.source.is_none()) {
                    (Some(path), _) => Some(path),
                    (None, true) => Some(retained.original.path.as_ref().ok_or(FileError::SourceFailed)?.0.clone()),
                    (None, false) => None,
                };
                let mut opened = if let Some(path) = path {
                    let (path, size, source) = if retained.offer.tree_entries.is_some() {
                        let root = tokio::task::spawn_blocking(move || Root::select(path)).await
                            .map_err(|_| FileError::SourceFailed)?.map_err(|_| FileError::SourceFailed)?;
                        (root.path, root.size, root.source.map_err(|_| FileError::SourceFailed)?)
                    } else {
                        let file = FileSelection::open(path).await.map_err(|_| FileError::SourceFailed)?;
                        (file.path, file.size, Outgoing::File(file.source))
                    };
                    if size != status.size {
                        return Err(FileError::IntegrityMismatch);
                    }
                    Some((path, owned_source(source)))
                } else {
                    None
                };
                let source = match &mut opened {
                    Some((_, source)) => source,
                    None => retained.source.as_mut().ok_or(FileError::SourceFailed)?,
                };
                let offer = service.prepare_offer(&status, source, retained.offer.selected_destination).await?;
                if offer != retained.offer {
                    return Err(FileError::IntegrityMismatch);
                }
                if let Some((path, source)) = opened {
                    retained.original.path = Some(journal::StoredPath(path));
                    retained.source = Some(source);
                }
                Ok(())
            };
            let checked = tokio::select! { biased;
                _ = cancel.cancelled() => Err(service.tasks.stop_reason(&id)),
                result = checked => result,
            };
            let result = match checked {
                Ok(()) => service.send_prepared(resources, retained, cancel, true).await,
                Err(reason) if !cancel.is_cancelled() || service.stopped.load(Ordering::Acquire) => {
                    service.paused_sends.lock().unwrap().insert(id.clone(), retained);
                    service.tasks.update(&id, |task| task.error = Some(reason));
                    Err(FileError::Paused)
                }
                Err(reason) => service.journal.remove(&id).and(Err(reason)),
            };
            if let Some(status) = service.tasks.finish_with(&id, &result, FileTaskStatus::clone) {
                service.shares.update_task(status);
            }
        }));
        Ok(())
    }

    #[cfg(feature = "nat-lab-test-hooks")]
    pub(crate) async fn test_file_records(
        self: &Arc<Self>,
        resources: Arc<ResourceEndpoint>,
        address: EndpointAddr,
    ) -> Result<DataStream, FileError> {
        let peer = address.id.to_string();
        if !self.member_pair(&peer) {
            return Err(FileError::Rejected);
        }
        self.authorize_file_contact(&peer, Purpose::Transfer)?;
        let deadline = n0_future::time::Instant::now() + crate::connection_budget::DEFAULT;
        let contact = resources
            .dial_service(address.clone(), MemberService::FileChannel)
            .await
            .map_err(file_contact_error)?;
        let initial = contact
            .channel(MemberService::FileChannel, None)
            .await
            .map_err(file_contact_error)?;
        let owner = self.clone();
        let (_, stream) = channel::open_framed(
            initial,
            self.channel_budget.clone(),
            deadline,
            Purpose::Transfer,
            move |at, previous| {
                let resources = resources.clone();
                let address = address.clone();
                let owner = owner.clone();
                let peer = peer.clone();
                async move {
                    owner
                        .authorize_file_contact(&peer, Purpose::Transfer)
                        .map_err(|_| FileError::AccessRevoked)?;
                    resources
                        .reconnect_channel(address, MemberService::FileChannel, at, &previous)
                        .await
                }
            },
        )
        .await?;
        Ok(stream)
    }

    fn authorize_file_contact(&self, peer: &str, purpose: Purpose) -> Result<(), FileError> {
        match purpose {
            Purpose::Transfer => self.check_send(peer),
            Purpose::CheckSender if self.stopped.load(Ordering::Acquire) => Err(FileError::ServiceDisabled),
            Purpose::CheckSender if self.permits(peer, true) => Ok(()),
            Purpose::CheckSender => Err(FileError::Rejected),
        }
    }

    async fn open_file_for(
        self: &Arc<Self>, resources: Arc<ResourceEndpoint>, address: EndpointAddr,
        deadline: n0_future::time::Instant, purpose: Purpose, scope: FileScope,
    ) -> Result<(SendStream<FileFlow<ServiceTransport>>, file_transfer::FileStream), FileError> {
        let peer = address.id.to_string();
        self.authorize_file_contact(&peer, purpose)?;
        let (flow, stream, guest_grant) = if self.member_pair(&peer) {
            scope.require(None)?;
            let contact = resources.dial_service(address.clone(), MemberService::FileChannel)
                .await.map_err(file_contact_error)?;
            let initial = contact.channel(MemberService::FileChannel, None).await.map_err(file_contact_error)?;
            let owner = self.clone();
            let (flow, stream) = channel::open(initial, self.channel_budget.clone(), deadline, purpose, move |at, previous| {
                let resources = resources.clone();
                let address = address.clone();
                let owner = owner.clone();
                let peer = peer.clone();
                async move {
                    owner.authorize_file_contact(&peer, purpose).map_err(|_| FileError::AccessRevoked)?;
                    resources.reconnect_channel(address, MemberService::FileChannel, at, &previous).await
                }
            }).await?;
            (flow, stream, None)
        } else {
            let connection = self.dials.connect(&resources, address, MemberService::Files)
                .await.map_err(file_contact_error)?;
            let mut stream = connection.stream(true).await.map_err(|error| {
                connection.peer_error().unwrap_or_else(|| file_transfer::wire(error))
            })?;
            let guest_grant = file_transfer::open_guest_files(
                &mut stream, self.local_invitation, scope, |grant| self.permits_guest_files(&peer, grant),
            ).await?;
            (
                FileFlow::Scoped(connection),
                file_transfer::FileStream::from_data(stream),
                Some(guest_grant),
            )
        };
        Ok((SendStream::new(flow, guest_grant, |flow| {
            if let FileFlow::Scoped(connection) = flow {
                connection.end(b"file send ended");
            }
        }), stream))
    }

    async fn prepare(
        self: &Arc<Self>,
        offer: &FileOffer,
        peer: &str,
        cancel: &tokio_util::sync::CancellationToken,
        retained_only: bool,
    ) -> Result<Partial, FileError> {
        let _preparing = PrepareGuard::enter(&self.preparing, &self.preparing_done);
        offer.validate()?;
        if cancel.is_cancelled() {
            return Err(self.tasks.stop_reason(&offer.id));
        }
        if !self.enabled() {
            return Err(FileError::ServiceDisabled);
        }
        if !self.permits(peer, true) {
            return Err(FileError::Rejected);
        }
        let generation = self.generation.load(Ordering::Acquire);
        self.enforce_access();
        self.expire_partials().await;
        let mut partials = self.partials.lock().await;
        if generation != self.generation.load(Ordering::Acquire) {
            return Err(FileError::ServiceDisabled);
        }
        if let Some(partial) = partials.get(&offer.id) {
            let partial = partial.clone();
            drop(partials);
            let matches = {
                let file = partial.lock().await;
                file.offer == *offer && file.peer == peer
            };
            return if matches {
                Ok(partial)
            } else {
                Err(FileError::Rejected)
            };
        }
        if retained_only {
            let (checkpoint, location) = self.journal.receive(&offer.id).ok_or(FileError::UnknownTask)?;
            if checkpoint.identity.offer != *offer || checkpoint.identity.peer != peer {
                return Err(FileError::Rejected);
            }
            drop(partials);
            let (adapter, hash, entries) = match location {
                journal::Location::File { path, identity } => {
                    let (sink, hash) = NativeSink::reopen(path.0, identity, &checkpoint).await?;
                    (ReceiveAdapter::File(sink), hash, Vec::new())
                }
                journal::Location::Tree { path, identity } => {
                    let (sink, hash, entries) = TreeSink::reopen(path.0, identity, self.journal.tree(&offer.id), &checkpoint).await?;
                    (ReceiveAdapter::Directory(sink), hash, entries)
                }
            };
            let mut partials = self.partials.lock().await;
            if cancel.is_cancelled() || generation != self.generation.load(Ordering::Acquire) {
                return Err(if cancel.is_cancelled() { self.tasks.stop_reason(&offer.id) } else { FileError::ServiceDisabled });
            }
            if let Some(partial) = partials.get(&offer.id) {
                let partial = partial.clone();
                drop(partials);
                let matches = {
                    let file = partial.lock().await;
                    file.offer == *offer && file.peer == peer
                };
                return if matches {
                    Ok(partial)
                } else {
                    Err(FileError::Rejected)
                };
            }
            let sink = ReceiveSink { task: offer.id.clone(), journal: self.journal.clone(), adapter };
            let partial = Arc::new(tokio::sync::Mutex::new(PartialFile::reopen(checkpoint, entries, sink, hash)));
            partials.insert(offer.id.clone(), partial.clone());
            return Ok(partial);
        }
        // Completed sinks are closed. Their cache bound is independent of
        // summary eviction/reuse by unrelated send or rejected receive tasks.
        if partials.len() >= file_transfer::TASK_HISTORY {
            let completed = partials.iter().find_map(|(id, partial)| {
                partial
                    .try_lock()
                    .ok()
                    .filter(|file| file.receipt.is_some())
                    .map(|_| id.clone())
            });
            if let Some(id) = completed {
                partials.remove(&id);
            } else {
                return Err(FileError::Busy);
            }
        }
        drop(partials);
        let dir = if offer.selected_destination {
            let destinations = self.destinations.lock().unwrap();
            let binding = destinations
                .values()
                .find(|target| {
                    target.peer == peer
                        && target.selection.items.iter().any(|item| {
                            item.id == offer.id
                                && item.name == offer.name
                                && item.size == offer.size
                                && item.tree_entries == offer.tree_entries
                        })
                })
                .ok_or(FileError::Rejected)?;
            binding.directory.clone()
        } else {
            self.directory
                .lock()
                .unwrap()
                .clone()
                .ok_or(FileError::ServiceDisabled)?
                .resolve()?
        };
        let adapter = if offer.tree_entries.is_some() {
            ReceiveAdapter::Directory(TreeSink::new(&dir, &offer.name)?.with_manifest(self.journal.tree(&offer.id)))
        } else {
            ReceiveAdapter::File(NativeSink::new(&dir, offer).await?)
        };
        let mut sink = ReceiveSink { task: offer.id.clone(), journal: self.journal.clone(), adapter };
        let mut partials = self.partials.lock().await;
        if cancel.is_cancelled() || generation != self.generation.load(Ordering::Acquire) {
            drop(partials);
            let reason = if cancel.is_cancelled() {
                self.tasks.stop_reason(&offer.id)
            } else {
                FileError::ServiceDisabled
            };
            let reason =
                file_transfer::reject_prepared(&mut sink, &self.tasks, &offer.id, reason).await;
            return Err(reason);
        }
        if let Some(partial) = partials.get(&offer.id) {
            let partial = partial.clone();
            drop(partials);
            let _ = sink.sink().discard().await;
            let matches = {
                let file = partial.lock().await;
                file.offer == *offer && file.peer == peer
            };
            return if matches {
                Ok(partial)
            } else {
                Err(FileError::Rejected)
            };
        }
        if partials.len() >= file_transfer::TASK_HISTORY {
            let completed = partials.iter().find_map(|(id, partial)| {
                partial
                    .try_lock()
                    .ok()
                    .filter(|file| file.receipt.is_some())
                    .map(|_| id.clone())
            });
            if let Some(id) = completed {
                partials.remove(&id);
            } else {
                drop(partials);
                let reason = file_transfer::reject_prepared(
                    &mut sink,
                    &self.tasks,
                    &offer.id,
                    FileError::Busy,
                )
                .await;
                return Err(reason);
            }
        }
        let partial = Arc::new(tokio::sync::Mutex::new(PartialFile::durable(
            offer.clone(),
            peer.into(),
            sink,
        )));
        partials.insert(offer.id.clone(), partial.clone());
        Ok(partial)
    }

    async fn reject_receive(&self, offer: &FileOffer, peer: &str, reason: FileError) {
        let partial = self.partials.lock().await.get(&offer.id).cloned();
        if let Some(partial) = partial {
            let remove = file_transfer::reject_owned_partial(
                &mut *partial.lock().await,
                &self.tasks,
                offer,
                peer,
                reason,
            )
            .await;
            if remove {
                self.partials.lock().await.remove(&offer.id);
            }
        } else {
            self.tasks.fail_receive(&offer.id, reason);
        }
    }

    /// Once file I/O can start, the service owns the entire future. The
    /// listener may abort its finite handshakes, but never an in-flight
    /// filesystem open/write/save whose completion must be joined at close.
    pub fn receive(self: &Arc<Self>, connection: ServiceTransport) {
        {
            let mut receivers = self.receivers.lock().unwrap();
            if self.stopped.load(Ordering::Acquire) {
                Self::abort_receiver(&connection, FileError::ServiceDisabled);
                return;
            }
            if receivers.len() >= 16 {
                Self::abort_receiver(&connection, FileError::Busy);
                return;
            }
            receivers.insert(connection.flow_id(), connection.clone());
        }
        let owner = ReceiveOwner {
            service: self.clone(),
            connection: connection.flow_id(),
        };
        self.track_job(tokio::spawn(async move {
            let owner = owner;
            owner.service.receive_inner(connection).await;
        }));
    }

    async fn receive_inner(self: &Arc<Self>, connection: ServiceTransport) {
        let remote = connection.remote_id();
        if let Some(member) = connection.member_connection() {
            let Ok(Some(pair)) = connection.take_channel() else { return };
            let data_id = connection.flow_id().1.expect("paired data stream");
            let Ok(origin) = MemberPair::origin(&member, MemberService::FileChannel, data_id) else { return };
            // A carrier replacement after process restart can only find the
            // old in-memory channel or report it absent. It never opens a
            // receive when the service is disabled.
            let peer = remote.to_string();
            self.channels.serve(remote, origin, connection, pair, self.channel_budget.clone(),
                |purpose, resume| self.authorize_file_request(&peer, purpose, resume),
                async |purpose, flow, stream| match purpose {
                    Purpose::Transfer => self.receive_operation(peer.clone(), flow, stream, None).await,
                    Purpose::CheckSender => file_transfer::answer_sender(stream, |task, grant| {
                        self.authorize_file_request(&peer, purpose, false).ok()?;
                        if grant.is_some() { return None; }
                        self.tasks.retains_send(task, &peer, None)
                    }).await,
                }).await;
        } else if self.member_pair(&remote.to_string()) {
            connection.abort(file_transfer::stop_code(FileError::Rejected), b"member files require a paired channel");
        } else if let Ok(mut stream) = connection.stream(false).await {
            let peer = remote.to_string();
            match file_transfer::accept_guest_files(
                &mut stream, self.local_invitation, |grant| self.permits_guest_files(&peer, grant),
            ).await {
                Ok(grant) => {
                    self.receive_operation(
                        peer,
                        FileFlow::Scoped(connection),
                        file_transfer::FileStream::from_data(stream),
                        Some(grant),
                    )
                    .await
                }
                Err(reason) => Self::abort_receiver(&connection, reason),
            }
        }
    }

    fn authorize_file_request(&self, peer: &str, purpose: Purpose, resume: bool) -> Result<(), FileError> {
        match purpose {
            Purpose::Transfer if !self.enabled() && !resume => Err(FileError::ServiceDisabled),
            Purpose::Transfer if self.permits(peer, true) => Ok(()),
            Purpose::CheckSender if self.member_pair(peer) && self.permits(peer, false) => Ok(()),
            _ => Err(FileError::Rejected),
        }
    }

    async fn receive_operation(
        self: &Arc<Self>,
        peer: String,
        connection: FileFlow<ServiceTransport>,
        mut stream: file_transfer::FileStream,
        guest_grant: Option<Hash>,
    ) {
        let request = match stream.read_control::<FileRequest>().await {
            Ok(request) => request,
            Err(_) => return,
        };
        let Some(request) = request.transfer_or_check_sender(&mut stream, |task, grant| {
            if grant != guest_grant || !self.permits(&peer, false)
                || !grant.is_some_and(|grant| self.permits_guest_files(&peer, grant))
            {
                return None;
            }
            self.tasks.retains_send(task, &peer, guest_grant)
        }).await else {
            wait_for_sender(&connection).await;
            return;
        };
        let enabled = self.enabled();
        let permitted = enabled && self.permits(&peer, true)
            && guest_grant.is_none_or(|grant| self.permits_guest_files(&peer, grant));
        let Some(request) = request
            .transfer_or_answer(&mut stream, &self.tasks, &peer, permitted, guest_grant,
                |offer| self.journal.cleanup(offer, &peer, guest_grant))
            .await
        else {
            wait_for_sender(&connection).await;
            return;
        };
        let offer = &request.offer;
        if !permitted {
            let reason = if enabled {
                FileError::Rejected
            } else {
                FileError::ServiceDisabled
            };
            let _ = stream.write_control(&Reply::Failed { reason }).await;
            let _ = stream.finish();
            wait_for_sender(&connection).await;
            return;
        }
        let needs_approval = self.enabled()
            && peer.parse().ok().is_some_and(|peer| {
                self.access
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|access| !access.member(peer) && access.can_receive(peer))
            });
        if offer.tree_entries.is_some() && (!self.member_pair(&peer) || offer.sha256.is_empty()) {
            let _ = stream
                .write_control(&Reply::Failed {
                    reason: FileError::Rejected,
                })
                .await;
            let _ = stream.finish();
            wait_for_sender(&connection).await;
            return;
        }
        let mut reservation = match request.reserve(&self.tasks, &peer, needs_approval) {
            Ok(reservation) => reservation,
            Err(reason) => {
                let _ = stream.write_control(&Reply::Failed { reason }).await;
                let _ = stream.finish();
                wait_for_sender(&connection).await;
                return;
            }
        };
        if let Err(reason) = reservation.await_approval(&connection).await {
            if reason == FileError::Interrupted && request.retained_only() {
                if let Some(cancel_reason) = reservation.try_release_retained_interrupted() {
                    self.reject_receive(offer, &peer, cancel_reason).await;
                }
            } else {
                self.reject_receive(offer, &peer, reason).await;
            }
            let _ = stream.write_control(&Reply::Failed { reason }).await;
            let _ = stream.finish();
            wait_for_sender(&connection).await;
            return;
        }
        if let Some(receipt) = reservation.completed_receipt() {
            let _ = stream.write_control(&Reply::Saved { receipt }).await;
            let _ = stream.finish();
            wait_for_sender(&connection).await;
            return;
        }
        reservation.preparing();
        let partial = match self
            .prepare(offer, &peer, &reservation.token(), request.retained_only())
            .await
        {
            Ok(partial) => partial,
            Err(reason) => {
                self.reject_receive(offer, &peer, reason).await;
                let _ = stream.write_control(&Reply::Failed { reason }).await;
                let _ = stream.finish();
                wait_for_sender(&connection).await;
                return;
            }
        };
        let mut partial = partial.lock().await;
        if partial.offer != *offer || partial.peer != peer {
            let remove = file_transfer::reject_owned_partial(
                &mut partial,
                &self.tasks,
                offer,
                &peer,
                FileError::Rejected,
            )
            .await;
            drop(partial);
            if remove {
                self.partials.lock().await.remove(&offer.id);
            }
            let _ = stream
                .write_control(&Reply::Failed {
                    reason: FileError::Rejected,
                })
                .await;
            let _ = stream.finish();
            wait_for_sender(&connection).await;
            return;
        }
        let id = offer.id.clone();
        let result =
            file_transfer::run_receive(&mut stream, &mut partial, &self.tasks, &connection, request.retained_only()).await;
        if result.is_err() && !matches!(result, Err(FileError::Interrupted | FileError::Paused)) {
            self.partials.lock().await.remove(&id);
        }
        drop(partial);
        wait_for_sender(&connection).await;
    }

    pub async fn close(&self) {
        self.stopped.store(true, Ordering::Release);
        self.tasks.stop_all(false, FileError::Interrupted);
        // Invalidate preparation before joining it. A pending create/open
        // must complete under its owner and clean up, rather than becoming a
        // fresh uncancelled receive after the close request.
        self.deactivate();
        self.close_receivers(FileError::Interrupted);
        let jobs = std::mem::take(&mut *self.jobs.lock().unwrap());
        for job in jobs {
            let _ = job.await;
        }
    }
}

async fn wait_for_sender(connection: &FileFlow<ServiceTransport>) {
    if let FileFlow::Scoped(connection) = connection {
        let _ = tokio::time::timeout(Duration::from_secs(5), connection.wait_for_drain()).await;
        connection.end(b"file receive ended");
    }
}

fn file_contact_error(error: crate::native_client::ClientError) -> FileError {
    if error.downcast_ref::<io::Error>().is_some_and(|cause| cause.kind() == io::ErrorKind::PermissionDenied) {
        FileError::Rejected
    } else {
        FileError::Interrupted
    }
}

#[cfg(test)]
mod storage_tests {
    use super::*;

    #[tokio::test]
    async fn manual_continue_checks_the_original_saved_object_and_prefix() {
        use sha2::{Digest, Sha256};

        let original = b"original bytes";
        let unrelated = b"unrelated txt!";
        assert_eq!(original.len(), unrelated.len());
        let prefix = hex::encode(Sha256::digest(original));
        for replace_object in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let offer = FileOffer {
                selected_destination: false,
                tree_entries: None,
                id: "00000000000000000000000000000000".into(),
                name: "received.txt".into(),
                size: original.len() as u64,
                sha256: prefix.clone(),
            };
            let mut sink = NativeSink::new(root.path(), &offer).await.unwrap();
            sink.write(0, original.to_vec()).await.unwrap();
            sink.checkpoint(offer.size).await.unwrap();
            let partial = sink.temporary.clone().unwrap();
            let detached = root.path().join("detached.partial");
            if replace_object {
                std::fs::rename(&partial, &detached).unwrap();
            }
            std::fs::write(&partial, unrelated).unwrap();
            assert_eq!(sink.resume(offer.size, &prefix).await, Err(FileError::UnknownTask));
            if replace_object {
                assert_eq!(sink.save().await, Err(FileError::SaveFailed));
            }
            sink.discard().await.unwrap();
            assert!(!root.path().join(&offer.name).exists());
            if replace_object {
                assert_eq!(std::fs::read(&partial).unwrap(), unrelated);
                assert_eq!(std::fs::read(&detached).unwrap(), original);
            }
        }
    }

    #[test]
    fn drag_file_requires_lowercase_hex_task_id() {
        let mut item = DragFile {
            id: "0123456789abcdef0123456789abcdef".into(),
            name: "sample.txt".into(),
            size: 10,
            tree_entries: None,
            preview: None,
        };
        assert!(item.valid());
        item.id = "0123456789ABCDEF0123456789abcdef".into();
        assert!(!item.valid(), "uppercase hex task_id must be rejected");
    }

    #[tokio::test]
    async fn update_access_rejects_stale_snapshot_from_overwriting_revocation() {
        use crate::native_network::NativeNetwork;
        use crate::native_services::NativeServices;
        use crate::service_policy::{Service, ServiceAction};

        let dir = tempfile::tempdir().unwrap();
        let node = NativeNetwork::create(dir.path().join("node")).await.unwrap();
        let mut services = NativeServices::load(&node).await.unwrap();
        let files = Arc::new(
            NativeFiles::open(
                node.admission_gate().clone(),
                crate::business_channel::ChannelContext::new(Default::default()).unwrap(),
                &node.directory,
                None,
            )
            .unwrap(),
        );
        let stale = services.access(&node).await.unwrap();
        assert_eq!(stale.ledger.records().len(), 0);

        services
            .apply(
                &node,
                &files,
                ServiceAction::Declare {
                    provider: node.node_key.verifying_key(),
                    service: Service::Files,
                    previous: None,
                    capable: true,
                    enabled: true,
                },
            )
            .await
            .unwrap();
        let newer = services.access(&node).await.unwrap();
        assert_eq!(newer.ledger.records().len(), 1);
        files.update_access(newer);
        files.update_access(stale);

        let guard = files.access.lock().unwrap();
        let current = guard.as_ref().expect("access installed");
        assert_eq!(
            current.ledger.records().len(),
            1,
            "stale snapshot must never overwrite newer revocation/policy state"
        );
        drop(guard);
        node.close().await;
    }

    #[tokio::test]
    async fn open_cancellable_stops_immediately_when_cancelled() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let root = tempfile::tempdir().unwrap();
        let sub = root.path().join("folder");
        std::fs::create_dir_all(&sub).unwrap();
        for idx in 0..8 {
            std::fs::write(sub.join(format!("f{idx}.txt")), b"payload").unwrap();
        }

        let cancelled = Arc::new(AtomicBool::new(true));
        let err = OwnedFileSelection::open_cancellable(vec![sub.clone()], Arc::clone(&cancelled))
            .await
            .err()
            .expect("pre-cancelled selection must fail immediately");
        assert_eq!(
            err.downcast_ref::<FileError>(),
            Some(&FileError::Cancelled),
            "expected FileError::Cancelled, got {err:?}"
        );

        let root_cancelled = AtomicBool::new(true);
        let root_err = tree::Root::select_cancellable(sub.clone(), &root_cancelled)
            .err()
            .expect("pre-cancelled Root::select_cancellable must return Interrupted");
        assert_eq!(root_err.kind(), std::io::ErrorKind::Interrupted);

        // Uncancelled path still opens the directory tree normally.
        cancelled.store(false, Ordering::Release);
        let ok = OwnedFileSelection::open_cancellable(vec![sub], cancelled)
            .await
            .expect("uncancelled selection should open");
        assert_eq!(ok.names().collect::<Vec<_>>(), vec!["folder"]);
    }
}

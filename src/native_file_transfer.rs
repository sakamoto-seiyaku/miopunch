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
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
};
use tokio_util::sync::CancellationToken;

#[cfg(feature = "nat-lab-test-hooks")]
use crate::data_stream::DataStream;
use crate::{
    business_channel::ChannelContext,
    data_stream::CHUNK_BYTES,
    file_transfer::{
        self, ACTIVE_TASKS, FileError, FileFuture, FileOffer, FileReceipt, FileRequest, FileScope,
        FileSink, FileSource, FileTaskStatus, FileTasks, FileTransport, FileUpload, NameUnits,
        PartialFile, ReceiveCheckpoint, Reply, SendError, SendProgress, SendStream,
        channel::{self, FileChannels, FileFlow, Purpose},
    },
    native_member_services::{MemberService, PeerDials, ServiceTransport},
    resources::ResourceEndpoint,
};

mod journal;
mod share;
mod tree;
pub(crate) mod tree_fs;
pub use share::{FileShareItem, FileShareItemOutcome, FileShareStatus, OwnedFileSelection};
use tree::{Outgoing, Root, TreeSink};

pub(crate) struct CompanionShareTree(tree::TreeSource);

impl CompanionShareTree {
    pub fn scan(root: std::fs::File, path: &Path) -> io::Result<Self> {
        Self::scan_cancellable(root, path, &AtomicBool::new(false))
    }

    pub(crate) fn scan_cancellable(
        root: std::fs::File,
        path: &Path,
        cancelled: &AtomicBool,
    ) -> io::Result<Self> {
        tree::TreeSource::scan_cancellable(root, path, cancelled).map(Self)
    }

    pub fn describe(&self) -> (u64, u64) {
        (self.0.total_size(), self.0.count())
    }

    pub fn manifest_page(&self, start: usize, limit: usize) -> Vec<file_transfer::TreeEntry> {
        self.0.manifest_page(start, limit)
    }

    pub async fn open(
        &self,
        entry: u64,
        relative: &Path,
        offset: u64,
    ) -> io::Result<(u64, SendBody)> {
        if entry == 0 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        if entry > self.0.count() {
            return Err(io::ErrorKind::NotFound.into());
        }
        let expected = self.0.relative_path(entry).map_err(io::Error::other)?;
        if relative != expected {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "share entry path mismatch",
            ));
        }
        let source = self
            .0
            .open_file((entry - 1) as usize)
            .await
            .map_err(io::Error::other)?;
        if offset > source.size {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut file = source.file;
        file.seek(std::io::SeekFrom::Start(offset)).await?;
        Ok((source.size, Box::new(file)))
    }
}

pub(crate) fn recover_legacy_storage(
    task: &str,
    record: serde_json::Value,
    manifest: Vec<serde_json::Value>,
) -> io::Result<bool> {
    journal::recover_legacy_storage(task, record, manifest)
}

pub type FileBackendCall<'a, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = io::Result<T>> + Send + 'a>>;
pub type ReceiveBody = Box<dyn FileSink + Send>;
pub type SendBody = Box<dyn tokio::io::AsyncRead + Unpin + Send>;

/// User-file storage for a node that cannot open the interactive user's paths.
pub trait ExternalFileTransferBackend: Send + Sync {
    fn attachment_id(&self) -> Option<u64>;
    fn receive_directory(&self) -> io::Result<Option<PathBuf>>;
    fn set_receive_directory(&self, directory: Option<PathBuf>) -> FileBackendCall<'_, PathBuf>;
    fn accept_inbound<'a>(
        &'a self,
        offer: &'a FileOffer,
        peer: &'a str,
    ) -> FileBackendCall<'a, ReceiveBody>;
    fn accept_inbound_at<'a>(
        &'a self,
        offer: &'a FileOffer,
        peer: &'a str,
        _directory: &'a Path,
    ) -> FileBackendCall<'a, ReceiveBody> {
        self.accept_inbound(offer, peer)
    }

    fn reopen_inbound<'a>(
        &'a self,
        _checkpoint: &'a ReceiveCheckpoint,
        _directory: &'a Path,
        _entries: &'a [file_transfer::TreeEntry],
    ) -> FileBackendCall<'a, (ReceiveBody, Sha256)> {
        Box::pin(async { Err(io::ErrorKind::Unsupported.into()) })
    }

    fn recover_legacy<'a>(
        &'a self,
        _task: &'a str,
        _record: serde_json::Value,
        _entries: &'a [serde_json::Value],
    ) -> FileBackendCall<'a, bool> {
        Box::pin(async { Err(io::ErrorKind::Unsupported.into()) })
    }

    fn lookup_published<'a>(
        &'a self,
        _offer: &'a FileOffer,
        _directory: &'a Path,
    ) -> FileBackendCall<'a, Option<PathBuf>> {
        Box::pin(async { Ok(None) })
    }

    fn cleanup_partial_at<'a>(
        &'a self,
        task: &'a str,
        _directory: &'a Path,
    ) -> FileBackendCall<'a, ()> {
        self.cleanup_partial(task)
    }
    fn cleanup_partial<'a>(&'a self, task: &'a str) -> FileBackendCall<'a, ()>;
    /// Open an approved file (or indexed child of an approved directory) at offset.
    fn open_approved_send_stream<'a>(
        &'a self,
        share: &'a str,
        entry_index: u32,
        tree_entry: Option<u64>,
        path: &'a Path,
        offset: u64,
    ) -> FileBackendCall<'a, (u64, SendBody)>;

    fn open_send_stream<'a>(
        &'a self,
        share: &'a str,
        path: &'a Path,
        offset: u64,
    ) -> FileBackendCall<'a, (u64, SendBody)> {
        self.open_approved_send_stream(share, 0, None, path, offset)
    }
}

fn storage_error(error: io::Error, otherwise: FileError) -> FileError {
    if error.kind() == io::ErrorKind::NotConnected {
        FileError::ServiceDisabled
    } else {
        otherwise
    }
}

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
            .filter(|name| native_basename(name))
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
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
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
    if file
        .metadata()
        .await
        .map_err(|_| FileError::SaveFailed)?
        .len()
        != offset
    {
        return Err(FileError::UnknownTask);
    }
    let digest = file_transfer::source_digest(&mut NativeSource::new(file, offset), offset)
        .await
        .map_err(|_| FileError::SaveFailed)?;
    if digest != prefix {
        return Err(FileError::UnknownTask);
    }
    Ok(())
}

async fn reopen_prefix(file: File, offset: u64, prefix: &str) -> Result<(File, Sha256), FileError> {
    let length = file
        .metadata()
        .await
        .map_err(|_| FileError::SaveFailed)?
        .len();
    if length < offset {
        return Err(FileError::UnknownTask);
    }
    let mut source = NativeSource::new(file, length);
    let hash = file_transfer::source_hash(&mut source, offset)
        .await
        .map_err(|_| FileError::SaveFailed)?;
    if hex::encode(hash.clone().finalize()) != prefix {
        return Err(FileError::UnknownTask);
    }
    if length > offset {
        source
            .file
            .set_len(offset)
            .await
            .map_err(|_| FileError::SaveFailed)?;
    }
    Ok((source.file, hash))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Publication {
    Staged,
    Unconfirmed,
    Durable,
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
    publication: Publication,
    retained: bool,
}
impl NativeSink {
    async fn new(directory: &Path, offer: &FileOffer) -> Result<Self, FileError> {
        if !native_basename(&offer.name) {
            return Err(FileError::SaveFailed);
        }
        let directory = directory.to_owned();
        let basename = offer.name.clone();
        tokio::task::spawn_blocking(move || {
            let temporary =
                directory.join(format!(".miocube-{:032x}.partial", rand::random::<u128>()));
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(windows)]
            options.read(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let file = options
                .open(&temporary)
                .map_err(|_| FileError::SaveFailed)?;
            let identity = match file_identity(&file) {
                Ok(identity) => identity,
                Err(_) => {
                    drop(file);
                    let _ = std::fs::remove_file(&temporary);
                    return Err(FileError::SaveFailed);
                }
            };
            let max_name = native_name_limit(&file);
            let mut sink = Self {
                file: Some(File::from_std(file)),
                cursor: None,
                identity,
                directory,
                temporary: Some(temporary),
                basename,
                max_name: 0,
                saved: None,
                publication: Publication::Staged,
                retained: false,
            };
            sink.max_name = max_name.map_err(|_| FileError::SaveFailed)?;
            if NATIVE_NAME_UNITS.len(&sink.basename) > sink.max_name {
                return Err(FileError::SaveFailed);
            }
            Ok(sink)
        })
        .await
        .map_err(|_| FileError::SaveFailed)?
    }

    async fn open_owned(
        path: PathBuf,
        identity: FileIdentity,
        writable: bool,
    ) -> Result<(File, usize), FileError> {
        tokio::task::spawn_blocking(move || {
            if path_identity(&path).map_err(|_| FileError::SaveFailed)? != Some(identity) {
                return Err(FileError::UnknownTask);
            }
            let file = std::fs::File::options()
                .read(true)
                .write(writable)
                .open(&path)
                .map_err(|_| FileError::SaveFailed)?;
            if file_identity(&file).map_err(|_| FileError::SaveFailed)? != identity {
                return Err(FileError::UnknownTask);
            }
            let limit = native_name_limit(&file).map_err(|_| FileError::SaveFailed)?;
            Ok((File::from_std(file), limit))
        })
        .await
        .map_err(|_| FileError::SaveFailed)?
    }

    async fn reopen(
        path: PathBuf,
        identity: FileIdentity,
        checkpoint: &ReceiveCheckpoint,
    ) -> Result<(Self, Sha256), FileError> {
        let (file, max_name) = Self::open_owned(path.clone(), identity, true).await?;
        let (file, hash) = reopen_prefix(file, checkpoint.offset, &checkpoint.prefix).await?;
        let directory = path.parent().ok_or(FileError::SaveFailed)?.to_owned();
        Ok((
            Self {
                file: Some(file),
                cursor: None,
                identity,
                directory,
                temporary: Some(path),
                basename: checkpoint.identity.offer.name.clone(),
                max_name,
                saved: None,
                publication: Publication::Staged,
                retained: true,
            },
            hash,
        ))
    }

    async fn durable_checkpoint(&mut self, offset: u64) -> Result<journal::Location, FileError> {
        let file = self.file.as_mut().ok_or(FileError::SaveFailed)?;
        file.flush().await.map_err(|_| FileError::SaveFailed)?;
        let path = self.temporary.as_ref().ok_or(FileError::UnknownTask)?;
        let length = file
            .metadata()
            .await
            .map_err(|_| FileError::SaveFailed)?
            .len();
        let named = path.clone();
        let identity = tokio::task::spawn_blocking(move || path_identity(&named))
            .await
            .map_err(|_| FileError::SaveFailed)?
            .map_err(|_| FileError::SaveFailed)?;
        if identity != Some(self.identity) || length < offset {
            return Err(FileError::UnknownTask);
        }
        if length > offset {
            file.set_len(offset)
                .await
                .map_err(|_| FileError::SaveFailed)?;
        }
        file.sync_all().await.map_err(|_| FileError::SaveFailed)?;
        if !self.retained {
            let directory = self.directory.clone();
            tokio::task::spawn_blocking(move || crate::native_files::sync_directory(&directory))
                .await
                .map_err(|_| FileError::SaveFailed)?
                .map_err(|_| FileError::SaveFailed)?;
        }
        Ok(journal::Location::File {
            path: journal::StoredPath(path.clone()),
            identity: self.identity,
        })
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
        if self.publication != Publication::Staged {
            return Err(FileError::SaveFailed);
        }
        if let Some(file) = self.file.take() {
            // Join a cancelled Tokio filesystem operation before closing its
            // Windows handle and deleting the private partial.
            drop(file.into_std().await);
        }
        self.remove_partial().map_err(|_| FileError::SaveFailed)
    }

    fn location(&self) -> Result<journal::Location, FileError> {
        let path = self.temporary.clone().ok_or(FileError::UnknownTask)?;
        Ok(journal::Location::File {
            path: journal::StoredPath(path),
            identity: self.identity,
        })
    }

    async fn save_with(
        &mut self,
        before: impl FnMut(&Path) -> Result<(), FileError> + Send,
    ) -> Result<String, FileError> {
        let size = self.close_for_publish(false).await?;
        self.publish(size, before)
    }

    async fn close_for_publish(&mut self, durable: bool) -> Result<u64, FileError> {
        let file = self.file.as_mut().ok_or(FileError::SaveFailed)?;
        file.flush().await.map_err(|_| FileError::SaveFailed)?;
        if !durable {
            file.sync_all().await.map_err(|_| FileError::SaveFailed)?;
        }
        let size = file
            .metadata()
            .await
            .map_err(|_| FileError::SaveFailed)?
            .len();
        drop(self.file.take());
        Ok(size)
    }

    fn publish(
        &mut self,
        size: u64,
        mut before: impl FnMut(&Path) -> Result<(), FileError>,
    ) -> Result<String, FileError> {
        let location = self.location()?;
        let temporary = self.temporary.as_ref().ok_or(FileError::SaveFailed)?;
        if path_identity(temporary).map_err(|_| FileError::SaveFailed)? != Some(self.identity) {
            return Err(FileError::SaveFailed);
        }
        let mut published = None;
        for name in publication_names(&self.basename, self.max_name, NATIVE_NAME_UNITS, || {
            tree_fs::open_root(&self.directory, true)
        }) {
            let destination = self.directory.join(&name);
            match std::fs::symlink_metadata(&destination) {
                Ok(_) => continue,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(_) => return Err(FileError::SaveFailed),
            }
            before(&destination)?;
            match crate::native_files::publish_file(temporary, &destination) {
                Ok(()) => {
                    self.publication = Publication::Unconfirmed;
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
        self.temporary = None;
        journal::confirm_publication(&location, &destination, size)?;
        self.publication = Publication::Durable;
        self.saved = Some(destination);
        Ok(name)
    }
}

#[cfg(windows)]
const NATIVE_NAME_UNITS: NameUnits = NameUnits::Utf16;
#[cfg(not(windows))]
const NATIVE_NAME_UNITS: NameUnits = NameUnits::Bytes;

/// A fresh bounded directory snapshot is cheaper than a long sequence of
/// failed opens. Never retain it across publications. Every hit outside the
/// proven prefix still goes through the normal exclusive publication path.
pub(crate) fn publication_names<'a>(
    name: &'a str,
    limit: usize,
    units: NameUnits,
    directory: impl FnOnce() -> io::Result<std::fs::File> + 'a,
) -> impl Iterator<Item = String> + 'a {
    const PROBES: usize = 16;
    file_transfer::saved_names(name, limit, units)
        .take(PROBES)
        .chain(
            std::iter::once_with(move || {
                let start = PROBES as u64 + 1;
                let skip = directory()
                    .and_then(|dir| tree_fs::names_bounded(&dir, 4096))
                    .map(|names| {
                        let names: BTreeSet<_> = names.into_iter().collect();
                        file_transfer::saved_names_from(name, limit, units, start)
                            .take_while(|candidate| names.contains(candidate))
                            .count() as u64
                    })
                    .unwrap_or_default();
                file_transfer::saved_names_from(name, limit, units, start + skip)
            })
            .flatten(),
        )
}

fn native_basename(name: &str) -> bool {
    if cfg!(windows) {
        file_transfer::is_windows_component(name)
    } else {
        file_transfer::is_basename(name)
    }
}

#[cfg(unix)]
fn native_name_limit(file: &impl std::os::fd::AsFd) -> io::Result<usize> {
    Ok((rustix::fs::fstatvfs(file)?.f_namemax as usize).min(file_transfer::MAX_BASENAME))
}

#[cfg(windows)]
fn native_name_limit(file: &impl std::os::windows::io::AsRawHandle) -> io::Result<usize> {
    use std::ptr::null_mut;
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
            let name = path.clone();
            let named = tokio::task::spawn_blocking(move || path_identity(&name))
                .await
                .map_err(|_| FileError::SaveFailed)?
                .map_err(|_| FileError::SaveFailed)?;
            if named != Some(self.identity)
                || file
                    .metadata()
                    .await
                    .map_err(|_| FileError::SaveFailed)?
                    .len()
                    != offset
            {
                return Err(FileError::UnknownTask);
            }
            Ok(())
        })
    }
    fn resume<'a>(&'a mut self, offset: u64, prefix: &'a str) -> FileFuture<'a, ()> {
        Box::pin(async move {
            let path = self.temporary.as_ref().ok_or(FileError::UnknownTask)?;
            let (file, _) = Self::open_owned(path.clone(), self.identity, false).await?;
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
        if !self.retained && self.publication == Publication::Staged {
            let _ = self.remove_partial();
        }
    }
}

enum ReceiveAdapter {
    File(NativeSink),
    Directory(TreeSink),
    // The first mandatory checkpoint joins this operation before any body
    // write. Keep ownership here if the receive future loses a cancel race.
    Starting(tokio::task::JoinHandle<(TreeSink, Result<(), FileError>)>),
    Moving,
    External(ReceiveBody),
    Companion {
        sink: ReceiveBody,
        directory: PathBuf,
        attachment_id: u64,
        backend: Arc<dyn ExternalFileTransferBackend>,
    },
}
struct ReceiveSink {
    pending_manifest: Option<file_transfer::TreeEntry>,
    publication: Option<tokio::task::JoinHandle<(ReceiveAdapter, Result<String, FileError>)>>,
    task: String,
    journal: journal::Journal,
    adapter: ReceiveAdapter,
    active: Option<(
        CancellationToken,
        FileFlow<ServiceTransport>,
        std::sync::Weak<NativeFiles>,
    )>,
}
impl ReceiveSink {
    // A lost network wait must never detach a rename from its owner.
    async fn join_publication(&mut self) -> Result<Option<String>, FileError> {
        let Some(job) = &mut self.publication else {
            return Ok(None);
        };
        let completed = job.await;
        self.publication = None;
        let (adapter, result) = completed.map_err(|_| FileError::SaveFailed)?;
        self.adapter = adapter;
        result.map(Some)
    }

    async fn finish_start(&mut self) -> Result<(), FileError> {
        if let ReceiveAdapter::Starting(job) = &mut self.adapter {
            let result = job.await;
            self.adapter = ReceiveAdapter::Moving;
            let (sink, status) = result.map_err(|_| FileError::SaveFailed)?;
            self.adapter = ReceiveAdapter::Directory(sink);
            status?;
        }
        Ok(())
    }

    fn sink(&mut self) -> &mut (dyn FileSink + Send) {
        match &mut self.adapter {
            ReceiveAdapter::Starting(_) | ReceiveAdapter::Moving => {
                unreachable!("tree entry fence not joined")
            }
            ReceiveAdapter::File(s) => s,
            ReceiveAdapter::Directory(s) => s,
            ReceiveAdapter::External(s) | ReceiveAdapter::Companion { sink: s, .. } => s.as_mut(),
        }
    }
}
impl FileSink for ReceiveSink {
    fn verify_tree(&mut self) -> FileFuture<'_, ()> {
        Box::pin(async move {
            self.finish_start().await?;
            self.sink().verify_tree().await
        })
    }

    fn release_unpublished_name(&mut self) {
        if let ReceiveAdapter::External(sink) | ReceiveAdapter::Companion { sink, .. } =
            &mut self.adapter
        {
            sink.release_unpublished_name();
        }
    }

    fn publication_committed(&self) -> bool {
        if self.publication.is_some() {
            return true;
        }
        match &self.adapter {
            ReceiveAdapter::File(sink) => sink.publication != Publication::Staged,
            ReceiveAdapter::Directory(sink) => sink.publication != Publication::Staged,
            ReceiveAdapter::External(sink) | ReceiveAdapter::Companion { sink, .. } => {
                sink.publication_committed()
            }
            ReceiveAdapter::Starting(_) | ReceiveAdapter::Moving => false,
        }
    }

    fn begin_entry(&mut self, entry: &file_transfer::TreeEntry) -> Result<(), FileError> {
        if matches!(self.adapter, ReceiveAdapter::Directory(_)) {
            let ReceiveAdapter::Directory(mut sink) =
                std::mem::replace(&mut self.adapter, ReceiveAdapter::Moving)
            else {
                unreachable!()
            };
            let entry = entry.clone();
            self.adapter = ReceiveAdapter::Starting(tokio::task::spawn_blocking(move || {
                let result = sink.begin_entry(&entry);
                (sink, result)
            }));
            return Ok(());
        }
        self.sink().begin_entry(entry)?;
        if matches!(self.adapter, ReceiveAdapter::Companion { .. }) {
            self.pending_manifest = Some(entry.clone());
        }
        Ok(())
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
        Box::pin(async move {
            self.finish_start().await?;
            self.sink().resume(offset, prefix).await
        })
    }
    fn persist<'a>(&'a mut self, checkpoint: &'a ReceiveCheckpoint) -> FileFuture<'a, ()> {
        Box::pin(async move {
            self.finish_start().await?;
            if let Some(entry) = self.pending_manifest.clone() {
                let task = self.task.clone();
                self.journal
                    .ordered(move |journal| journal.tree(&task).write(&entry, None))
                    .await?;
                self.pending_manifest = None;
            }
            let offset = checkpoint.file_offset();
            let location = match &mut self.adapter {
                ReceiveAdapter::Starting(_) | ReceiveAdapter::Moving => {
                    return Err(FileError::SaveFailed);
                }
                ReceiveAdapter::File(sink) => sink.durable_checkpoint(offset).await?,
                ReceiveAdapter::Directory(sink) => sink.durable_checkpoint(offset).await?,
                ReceiveAdapter::External(sink) => return sink.persist(checkpoint).await,
                ReceiveAdapter::Companion {
                    sink, directory, ..
                } => {
                    sink.persist(checkpoint).await?;
                    journal::Location::Companion {
                        directory: journal::StoredPath(directory.clone()),
                    }
                }
            };
            self.journal
                .commit(journal::Record::Receive {
                    checkpoint: checkpoint.clone(),
                    location,
                })
                .await?;
            match &mut self.adapter {
                ReceiveAdapter::Starting(_) | ReceiveAdapter::Moving => {
                    return Err(FileError::SaveFailed);
                }
                ReceiveAdapter::File(sink) => sink.retained = true,
                ReceiveAdapter::Directory(sink) => sink.retain(),
                ReceiveAdapter::Companion { .. } => (),
                ReceiveAdapter::External(_) => {
                    unreachable!("external sink does not use a local journal")
                }
            }
            Ok(())
        })
    }
    fn persist_receipt<'a>(
        &'a mut self,
        checkpoint: &'a ReceiveCheckpoint,
        receipt: &'a FileReceipt,
    ) -> FileFuture<'a, ()> {
        Box::pin(async move {
            if let ReceiveAdapter::External(sink) = &mut self.adapter {
                return sink.persist_receipt(checkpoint, receipt).await;
            }
            let location =
                journal::StoredPath(self.local_path().ok_or(FileError::SaveFailed)?.to_owned());
            self.journal
                .commit(journal::Record::Saved {
                    identity: checkpoint.identity.clone(),
                    receipt: receipt.clone(),
                    location,
                })
                .await
        })
    }
    fn save_checkpoint<'a>(
        &'a mut self,
        checkpoint: &'a ReceiveCheckpoint,
    ) -> FileFuture<'a, String> {
        Box::pin(async move {
            let size = match &mut self.adapter {
                ReceiveAdapter::Starting(_) | ReceiveAdapter::Moving => {
                    return Err(FileError::SaveFailed);
                }
                ReceiveAdapter::File(sink) => sink.close_for_publish(true).await?,
                ReceiveAdapter::Directory(_) => 0,
                ReceiveAdapter::External(sink) | ReceiveAdapter::Companion { sink, .. } => {
                    return sink.save_checkpoint(checkpoint).await;
                }
            };
            if checkpoint.identity.offer.tree_entries.is_none() && size != checkpoint.offset {
                return Err(FileError::IntegrityMismatch);
            }
            let journal = self.journal.clone();
            let checkpoint = checkpoint.clone();
            let cancel = self
                .active
                .as_ref()
                .map(|(token, _, _)| token.child_token())
                .unwrap_or_default();
            let _cancel_on_drop = cancel.clone().drop_guard();
            let mut adapter = std::mem::replace(&mut self.adapter, ReceiveAdapter::Moving);
            self.publication = Some(tokio::task::spawn_blocking(move || {
                let location = match &adapter {
                    ReceiveAdapter::File(sink) => sink.location(),
                    ReceiveAdapter::Directory(sink) => sink.location(),
                    _ => unreachable!("only local storage publishes here"),
                };
                let before = |destination: &Path| {
                    if cancel.is_cancelled() {
                        return Err(FileError::Interrupted);
                    }
                    journal.before_publish(&checkpoint, location.clone()?, destination)?;
                    if cancel.is_cancelled() {
                        return Err(FileError::Interrupted);
                    }
                    Ok(())
                };
                let result = match &mut adapter {
                    ReceiveAdapter::File(sink) => sink.publish(size, before),
                    ReceiveAdapter::Directory(sink) => sink.publish(&cancel, before),
                    _ => unreachable!("only local storage publishes here"),
                };
                (adapter, result)
            }));
            self.join_publication().await?.ok_or(FileError::SaveFailed)
        })
    }

    fn saved_during_close(&mut self) -> FileFuture<'_, Option<String>> {
        Box::pin(async move {
            if let ReceiveAdapter::External(sink) | ReceiveAdapter::Companion { sink, .. } =
                &mut self.adapter
            {
                return sink.saved_during_close().await;
            }
            match self.join_publication().await {
                Err(FileError::Interrupted) => {
                    // A close won before rename. Restore the owned handle so
                    // the forced pause checkpoint can retain this prefix.
                    if let ReceiveAdapter::File(sink) = &mut self.adapter {
                        let path = sink.temporary.as_ref().ok_or(FileError::SaveFailed)?;
                        let (file, _) =
                            NativeSink::open_owned(path.clone(), sink.identity, true).await?;
                        sink.cursor = None;
                        sink.file = Some(file);
                    }
                    Ok(None)
                }
                result => result,
            }
        })
    }

    fn save(&mut self) -> FileFuture<'_, String> {
        self.sink().save()
    }
    fn discard(&mut self) -> FileFuture<'_, ()> {
        Box::pin(async move {
            // Join even a failed create: cleanup still needs its acquired identities.
            let _ = self.finish_start().await;
            match &mut self.adapter {
                ReceiveAdapter::Moving | ReceiveAdapter::Starting(_) => {
                    return Err(FileError::SaveFailed);
                }
                ReceiveAdapter::External(sink) => return sink.discard().await,
                ReceiveAdapter::Companion {
                    sink,
                    backend,
                    attachment_id,
                    ..
                } => {
                    if let Some((cancel, connection, service)) = &self.active
                        && (!cancel.is_cancelled()
                            || service.upgrade().is_some_and(|service| {
                                service.tasks.stop_reason(&self.task) == FileError::Interrupted
                            }))
                        && backend.attachment_id() != Some(*attachment_id)
                        && self.journal.receive(&self.task).is_some()
                    {
                        connection.abort(
                            file_transfer::stop_code(FileError::Interrupted),
                            b"companion disconnected with durable partial",
                        );
                        return Err(FileError::Interrupted);
                    }
                    if let Some((checkpoint, directory)) = self
                        .journal
                        .ordered({
                            let task = self.task.clone();
                            move |journal| journal.begin_companion_cleanup(&task)
                        })
                        .await?
                    {
                        backend
                            .cleanup_partial_at(&self.task, &directory)
                            .await
                            .map_err(|error| storage_error(error, FileError::SaveFailed))?;
                        return self
                            .journal
                            .commit(journal::Record::Cleared {
                                identity: checkpoint.identity,
                                staging: None,
                            })
                            .await;
                    }
                    return sink.discard().await;
                }
                _ => {}
            }
            if self.publication_committed() {
                return Err(FileError::SaveFailed);
            }
            match &mut self.adapter {
                ReceiveAdapter::File(sink) => {
                    if let Some(file) = sink.file.take() {
                        drop(file.into_std().await);
                    }
                }
                ReceiveAdapter::Directory(sink) => sink.close_current().await,
                _ => return Err(FileError::SaveFailed),
            }
            let mut adapter = std::mem::replace(&mut self.adapter, ReceiveAdapter::Moving);
            let task = self.task.clone();
            let (adapter, result) = self
                .journal
                .ordered(move |journal| {
                    let cleanup = match &mut adapter {
                        ReceiveAdapter::File(sink) => {
                            sink.remove_partial().map_err(|_| FileError::SaveFailed)
                        }
                        ReceiveAdapter::Directory(sink) => sink.cleanup(),
                        _ => unreachable!(),
                    };
                    Ok((adapter, cleanup.and_then(|_| journal.remove(&task))))
                })
                .await?;
            self.adapter = adapter;
            result
        })
    }
    fn local_path(&self) -> Option<&Path> {
        match &self.adapter {
            ReceiveAdapter::Starting(_) | ReceiveAdapter::Moving => None,
            ReceiveAdapter::File(s) => s.local_path(),
            ReceiveAdapter::Directory(s) => s.local_path(),
            ReceiveAdapter::External(s) | ReceiveAdapter::Companion { sink: s, .. } => {
                s.local_path()
            }
        }
    }
    fn partial_path(&self) -> Option<PathBuf> {
        match &self.adapter {
            ReceiveAdapter::Starting(_) | ReceiveAdapter::Moving => None,
            ReceiveAdapter::File(s) => s.partial_path(),
            ReceiveAdapter::Directory(s) => s.partial_path(),
            ReceiveAdapter::External(s) | ReceiveAdapter::Companion { sink: s, .. } => {
                s.partial_path()
            }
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
            && native_basename(&self.name)
            && self.name.encode_utf16().count() <= file_transfer::MAX_BASENAME
            && self.preview.as_ref().is_none_or(|entries| {
                self.tree_entries == Some(entries.len() as u64)
                    && entries
                        .iter()
                        .filter_map(|entry| entry.size)
                        .try_fold(0u64, u64::checked_add)
                        == Some(self.size)
                    && entries.iter().enumerate().all(|(index, entry)| {
                        native_basename(&entry.name)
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

#[cfg(any(windows, test))]
pub(crate) trait DropDestinationStorage: Send + Sync {
    fn open_receive<'a>(&'a self, offer: &'a FileOffer) -> FileFuture<'a, ReceiveBody>;
}

#[derive(Clone)]
enum DropDestination {
    Local(PathBuf),
    #[cfg(any(windows, test))]
    Companion(Arc<dyn DropDestinationStorage>),
}

struct SelectedDestination {
    peer: String,
    selection: DragSelection,
    destination: DropDestination,
    cancel: tokio_util::sync::CancellationToken,
}

pub(crate) trait DragSource: Send + Sync {
    fn open(&self, index: usize, entry: Option<u64>, size: u64) -> Box<dyn FileSource + Send>;
    fn manifest(&self, index: usize, count: u64) -> FileFuture<'_, Vec<DragEntry>>;
}

/// A root in a companion-owned selection. Only the reader can open its contents.
struct CompanionSource {
    reader: Arc<dyn DragSource>,
    index: usize,
    tree_entries: Option<u64>,
}

/// Companion-only source. Keep a file handle or directory root plus object
/// identities; a later index lookup cannot retarget the original selection.
#[cfg(any(windows, test))]
pub(crate) enum InteractiveDragSource {
    File {
        size: u64,
        source: Arc<tokio::sync::Mutex<NativeSource>>,
    },
    Tree(Arc<InteractiveDragTree>),
}

#[cfg(any(windows, test))]
pub(crate) struct InteractiveDragTree {
    root: std::fs::File,
    entries: Vec<DragEntry>,
    keys: Vec<DragEntryKey>,
}

#[cfg(any(windows, test))]
#[derive(Clone, Copy)]
enum DragEntryKey {
    File(tree_fs::FileVersion),
    Directory(FileIdentity),
}

#[cfg(any(windows, test))]
impl InteractiveDragSource {
    /// Reject an impossible descriptor before opening any root. The wire
    /// always needs at least the UTF-8 basename and a 32-byte task ID.
    pub(crate) fn preflight(paths: &[PathBuf], budget: usize) -> io::Result<()> {
        if paths.is_empty() || paths.len() > budget / 33 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut remaining = budget;
        for path in paths {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or(io::ErrorKind::InvalidInput)?;
            tree_fs::component(name)?;
            remaining = remaining
                .checked_sub(32 + name.len())
                .ok_or(io::ErrorKind::InvalidInput)?;
        }
        Ok(())
    }

    pub fn select(path: &Path, cancel: &CancellationToken) -> io::Result<(DragFile, Self)> {
        if cancel.is_cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| io::Error::other("missing drag basename"))?;
        tree_fs::component(name)?;
        let root = tree_fs::open_root(path, false)?;
        let metadata = root.metadata()?;
        let (size, count, preview, source) = if metadata.is_file() {
            let size = metadata.len();
            (
                size,
                None,
                None,
                Self::File {
                    size,
                    source: Arc::new(tokio::sync::Mutex::new(NativeSource::new(
                        File::from_std(root),
                        size,
                    ))),
                },
            )
        } else {
            let (tree, size) = InteractiveDragTree::scan(root, cancel)?;
            let count = Some(tree.entries.len() as u64);
            let preview = (tree.entries.len() <= 4096).then(|| tree.entries.clone());
            (size, count, preview, Self::Tree(Arc::new(tree)))
        };
        Ok((
            DragFile {
                id: NativeFiles::new_task_id(),
                name: name.into(),
                size,
                tree_entries: count,
                preview,
            },
            source,
        ))
    }

    pub fn manifest(&self) -> Option<&[DragEntry]> {
        match self {
            Self::File { .. } => None,
            Self::Tree(tree) => Some(&tree.entries),
        }
    }

    pub async fn open(
        &self,
        entry: Option<u64>,
    ) -> Result<(u64, Box<dyn FileSource + Send>), FileError> {
        match (self, entry) {
            (Self::File { size, source }, None) => {
                Ok((*size, Box::new(PinnedDragFile(source.clone()))))
            }
            (Self::Tree(tree), Some(entry)) => {
                let tree = tree.clone();
                tokio::task::spawn_blocking(move || {
                    let (size, source) =
                        tree.open_file(entry).map_err(|_| FileError::SourceFailed)?;
                    Ok((size, Box::new(source) as Box<dyn FileSource + Send>))
                })
                .await
                .map_err(|_| FileError::SourceFailed)?
            }
            _ => Err(FileError::SourceFailed),
        }
    }
}

#[cfg(any(windows, test))]
struct PinnedDragFile(Arc<tokio::sync::Mutex<NativeSource>>);

#[cfg(any(windows, test))]
impl FileSource for PinnedDragFile {
    fn read_at(&mut self, offset: u64, length: usize) -> FileFuture<'_, Vec<u8>> {
        Box::pin(async move { self.0.lock().await.read_at(offset, length).await })
    }
}

#[cfg(any(windows, test))]
impl InteractiveDragTree {
    fn scan(root: std::fs::File, cancel: &CancellationToken) -> io::Result<(Self, u64)> {
        use std::collections::VecDeque;
        let mut tree = Self {
            root,
            entries: Vec::new(),
            keys: Vec::new(),
        };
        let mut directories = VecDeque::from([(0, 0)]);
        let mut total = 0u64;
        while let Some((parent, depth)) = directories.pop_front() {
            let directory = tree.directory(parent)?;
            let remaining = file_transfer::MAX_TREE_ENTRIES - tree.entries.len() as u64;
            for name in tree_fs::names_bounded(&directory, remaining)? {
                if cancel.is_cancelled() {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        FileError::Cancelled,
                    ));
                }
                let child = tree_fs::open_child(&directory, &name)?;
                let metadata = child.metadata()?;
                tree_fs::check_object(&metadata)?;
                let (size, key) = if metadata.is_dir() {
                    let depth = tree_fs::child_directory_depth(depth)?;
                    directories.push_back((tree.entries.len() + 1, depth));
                    (None, DragEntryKey::Directory(file_identity(&child)?))
                } else {
                    let size = metadata.len();
                    total = total
                        .checked_add(size)
                        .ok_or_else(|| io::Error::other("drag tree size overflow"))?;
                    (
                        Some(size),
                        DragEntryKey::File(tree_fs::FileVersion::from_handle(&child, &metadata)?),
                    )
                };
                tree.entries.push(DragEntry { parent, name, size });
                tree.keys.push(key);
            }
        }
        Ok((tree, total))
    }

    fn directory(&self, mut id: usize) -> io::Result<std::fs::File> {
        let mut chain = Vec::new();
        while id != 0 {
            let entry = &self.entries[id - 1];
            let DragEntryKey::Directory(key) = self.keys[id - 1] else {
                return Err(io::Error::other("drag entry is not a directory"));
            };
            chain.push((&entry.name, key));
            id = entry.parent;
        }
        let mut directory = self.root.try_clone()?;
        for (name, expected) in chain.into_iter().rev() {
            let child = tree_fs::open_child(&directory, name)?;
            let metadata = child.metadata()?;
            tree_fs::check_object(&metadata)?;
            if !metadata.is_dir() || file_identity(&child)? != expected {
                return Err(io::Error::other("drag directory was replaced"));
            }
            directory = child;
        }
        Ok(directory)
    }

    fn open_file(&self, id: u64) -> io::Result<(u64, NativeSource)> {
        let index = id
            .checked_sub(1)
            .and_then(|index| usize::try_from(index).ok())
            .filter(|&index| index < self.entries.len())
            .ok_or_else(|| io::Error::other("unknown drag entry"))?;
        let entry = &self.entries[index];
        let DragEntryKey::File(expected) = self.keys[index] else {
            return Err(io::Error::other("drag entry is not a file"));
        };
        let parent = self.directory(entry.parent)?;
        let file = tree_fs::open_child(&parent, &entry.name)?;
        let metadata = file.metadata()?;
        tree_fs::check_object(&metadata)?;
        if !metadata.is_file() || tree_fs::FileVersion::from_handle(&file, &metadata)? != expected {
            return Err(io::Error::other("drag file was replaced"));
        }
        let size = metadata.len();
        Ok((size, NativeSource::new(File::from_std(file), size)))
    }
}

#[cfg(any(windows, test))]
pub(crate) async fn open_drag_destination(
    directory: &Path,
    offer: &FileOffer,
) -> Result<ReceiveBody, FileError> {
    if offer.tree_entries.is_some() {
        let directory = directory.to_owned();
        let name = offer.name.clone();
        let sink = tokio::task::spawn_blocking(move || TreeSink::new(&directory, &name))
            .await
            .map_err(|_| FileError::SaveFailed)??;
        Ok(Box::new(sink))
    } else {
        Ok(Box::new(NativeSink::new(directory, offer).await?))
    }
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

struct SealedReader(Arc<Mutex<crate::spool_file::SpoolFile>>);

impl FileSource for SealedReader {
    fn read_at(&mut self, offset: u64, length: usize) -> FileFuture<'_, Vec<u8>> {
        let spool = self.0.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let mut bytes = vec![0; length];
                spool
                    .lock()
                    .unwrap()
                    .read_exact_at(offset, &mut bytes)
                    .map_err(|_| FileError::SourceFailed)?;
                Ok(bytes)
            })
            .await
            .map_err(|_| FileError::SourceFailed)?
        })
    }
}

enum SendSource<S = NativeSource> {
    Local {
        path: Option<PathBuf>,
        source: Outgoing<S>,
    },
    Companion(CompanionSource),
}

enum PreparedSource {
    Local(OwnedSource),
    CompanionFile(Box<dyn FileSource + Send>),
    CompanionTree(CompanionTreeUpload),
}

impl FileUpload for PreparedSource {
    fn transfer<'a>(
        &'a mut self,
        stream: file_transfer::FileStream,
        offer: &'a FileOffer,
        progress: &'a mut SendProgress<'_>,
    ) -> FileFuture<'a, FileReceipt, SendError> {
        match self {
            Self::Local(source) => source.transfer(stream, offer, progress),
            Self::CompanionFile(source) => Box::pin(async move {
                let mut stream = stream;
                file_transfer::transfer_file(&mut stream, offer, source, progress)
                    .await
                    .map_err(companion_send_error)
            }),
            Self::CompanionTree(source) => Box::pin(source.transfer_tree(stream, offer, progress)),
        }
    }
}

async fn companion_file_digests(
    source: &mut (dyn FileSource + Send),
    size: u64,
) -> Result<(String, [u8; 32]), FileError> {
    let mut sha = Sha256::new();
    let mut blake = blake3::Hasher::new();
    let mut offset = 0;
    while offset < size {
        let count = (size - offset).min(CHUNK_BYTES as u64) as usize;
        let bytes = source.read_at(offset, count).await?;
        if bytes.len() != count {
            return Err(FileError::SourceFailed);
        }
        sha.update(&bytes);
        blake.update(&bytes);
        offset += count as u64;
    }
    Ok((hex::encode(sha.finalize()), *blake.finalize().as_bytes()))
}

fn companion_send_error(error: SendError) -> SendError {
    match error {
        SendError::Failed(FileError::Interrupted) => SendError::Unconfirmed(FileError::Interrupted),
        error => error,
    }
}

struct CompanionTreeUpload {
    source: Arc<dyn DragSource>,
    index: usize,
    entries: Vec<file_transfer::TreeEntry>,
}

impl CompanionTreeUpload {
    async fn prepare(
        source: Arc<dyn DragSource>,
        index: usize,
        count: u64,
        size: u64,
    ) -> Result<Self, FileError> {
        if count > file_transfer::MAX_TREE_ENTRIES {
            return Err(FileError::InvalidFile);
        }
        use file_transfer::{TreeEntry, TreeKind};
        let manifest = source.manifest(index, count).await?;
        let mut depth = vec![Some(0u16)];
        let mut total = 0u64;
        let mut entries = Vec::with_capacity(manifest.len());
        for item in manifest {
            let parent = depth
                .get(item.parent)
                .copied()
                .flatten()
                .ok_or(FileError::InvalidFile)?;
            if !native_basename(&item.name)
                || item.name.encode_utf16().count() > file_transfer::MAX_BASENAME
            {
                return Err(FileError::InvalidFile);
            }
            let kind = if let Some(size) = item.size {
                total = total.checked_add(size).ok_or(FileError::InvalidFile)?;
                depth.push(None);
                TreeKind::File {
                    size,
                    sha256: String::new(),
                }
            } else {
                if parent == file_transfer::MAX_TREE_DEPTH {
                    return Err(FileError::InvalidFile);
                }
                depth.push(Some(parent + 1));
                TreeKind::Directory
            };
            entries.push(TreeEntry {
                id: entries.len() as u64 + 1,
                parent: item.parent as u64,
                name: item.name,
                kind,
            });
        }
        if entries.len() as u64 != count || total != size {
            return Err(FileError::InvalidFile);
        }
        Ok(Self {
            source,
            index,
            entries,
        })
    }

    async fn digest(&mut self) -> Result<String, FileError> {
        use file_transfer::{TreeKind, update_tree_digest};
        let mut digest = Sha256::new();
        for entry in &mut self.entries {
            if let TreeKind::File { size, sha256 } = &mut entry.kind {
                let mut file = self.source.open(self.index, Some(entry.id), *size);
                *sha256 = file_transfer::source_digest(&mut file, *size).await?;
            }
            update_tree_digest(&mut digest, entry);
        }
        Ok(hex::encode(digest.finalize()))
    }

    async fn transfer_tree(
        &mut self,
        mut stream: file_transfer::FileStream,
        offer: &FileOffer,
        progress: &mut SendProgress<'_>,
    ) -> Result<FileReceipt, SendError> {
        use file_transfer::{
            BodyMode, FILE_BODY_CHUNK_BYTES, TreeKind, UploadObserver, UploadProgress,
        };
        let (next, mut offset, received) =
            match stream.read_control().await.map_err(SendError::wire)? {
                Reply::TreeReady {
                    next,
                    offset,
                    received,
                } if next != 0 && next <= self.entries.len() as u64 + 1 => {
                    (next as usize - 1, offset, received)
                }
                Reply::Saved { receipt } => return SendError::receipt(offer, receipt),
                Reply::Failed { reason } => return Err(SendError::reply(reason)),
                _ => return Err(SendError::Unconfirmed(FileError::InvalidFile)),
            };
        let size_of = |entry: &file_transfer::TreeEntry| match entry.kind {
            TreeKind::Directory => 0,
            TreeKind::File { size, .. } => size,
        };
        if offset > self.entries.get(next).map_or(0, size_of)
            || self.entries[..next]
                .iter()
                .map(size_of)
                .sum::<u64>()
                .checked_add(offset)
                != Some(received)
        {
            return Err(SendError::Unconfirmed(FileError::InvalidFile));
        }
        progress.ready(received).await?;
        let (mut writer, mut reader) = stream.split();
        let limit = match writer.body_mode() {
            BodyMode::RawStream => FILE_BODY_CHUNK_BYTES,
            BodyMode::Framed => CHUNK_BYTES,
        };
        let send = async {
            let mut sent = received;
            for entry in &self.entries[next..] {
                writer.write_control(entry).await.map_err(SendError::wire)?;
                let size = size_of(entry);
                if offset < size {
                    let mut file = self.source.open(self.index, Some(entry.id), size);
                    while offset < size {
                        let count = (size - offset).min(limit as u64) as usize;
                        let bytes = file
                            .read_at(offset, count)
                            .await
                            .map_err(|error| companion_send_error(error.into()))?;
                        writer
                            .write_body_chunk(bytes)
                            .await
                            .map_err(SendError::wire)?;
                        offset += count as u64;
                        sent += count as u64;
                        progress.update(UploadProgress::Bytes {
                            sent,
                            resumed: received,
                        });
                    }
                }
                offset = 0;
            }
            progress.finishing().await?;
            writer.write_body_end().await.map_err(SendError::wire)?;
            writer.finish().map_err(SendError::wire)
        };
        tokio::select! {
            biased;
            result = send => result?,
            reply = reader.read_control_without_timeout::<Reply>() => {
                return match reply.map_err(SendError::wire)? {
                    Some(Reply::Failed { reason }) => Err(SendError::reply(reason)),
                    _ => Err(SendError::Unconfirmed(FileError::Interrupted)),
                };
            }
        }
        match reader.read_control().await.map_err(SendError::wire)? {
            Reply::Saved { receipt } => SendError::receipt(offer, receipt),
            Reply::Failed { reason } => Err(SendError::reply(reason)),
            _ => Err(SendError::Unconfirmed(FileError::InvalidFile)),
        }
    }
}

pub(crate) enum SendRecovery {
    CheckResult,
    Original,
    Path(PathBuf),
    Staged {
        size: u64,
        source: Box<dyn FileSource + Send>,
    },
    Companion {
        descriptor: DragFile,
        source: Arc<dyn DragSource>,
    },
}

struct RetainedSend {
    original: journal::Source,
    offer: FileOffer,
    source: Option<PreparedSource>,
    commit_possible: bool,
}

impl RetainedSend {
    fn needs_source(&self) -> bool {
        self.source.is_none() && self.original.path.is_none()
    }

    fn check_selection(&self, size: u64, tree_entries: Option<u64>) -> Result<(), FileError> {
        if size != self.offer.size || tree_entries != self.offer.tree_entries {
            return Err(FileError::IntegrityMismatch);
        }
        Ok(())
    }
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
    access: Mutex<Option<Arc<crate::service_policy::ServiceAccess>>>,
    directory: Mutex<Option<ReceiveDirectory>>,
    external_backend: Mutex<Option<Arc<dyn ExternalFileTransferBackend>>>,
    clipboard_reads: Mutex<CancellationToken>,
    destinations: Mutex<BTreeMap<String, Arc<SelectedDestination>>>,
    partials: tokio::sync::Mutex<BTreeMap<String, Partial>>,
    paused_probes: Mutex<BTreeMap<String, (tokio::time::Instant, u8)>>,
    access_changed: tokio::sync::Notify,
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

#[cfg(target_os = "android")]
impl crate::native_client::NativeClient {
    /// Capture the notification cursor before enumerating durable private files.
    pub fn pending_file_exports(&self) -> (u64, Vec<file_transfer::ReceivedFile<PathBuf>>) {
        let runtime = self.runtime();
        let files = &runtime.files;
        (
            files.tasks.receipt_revision(),
            files.journal.pending_exports(),
        )
    }

    /// Call only after Downloads durably owns this exact source and its retry
    /// state or terminal result. Re-acknowledge retained rows after each open.
    pub fn acknowledge_file_export(
        &self,
        file: &file_transfer::ReceivedFile<PathBuf>,
    ) -> Result<(), FileError> {
        self.runtime().files.journal.acknowledge_export(file)
    }
}

#[cfg(feature = "nat-lab-test-hooks")]
impl crate::native_client::NativeClient {
    pub fn test_fail_file_settlement(&self, operation: &'static str) {
        self.runtime().files.journal.probe().fail = Some(operation);
    }

    pub fn test_file_settlement(&self) -> (Option<(String, &'static str)>, usize) {
        let runtime = self.runtime();
        let probe = runtime.files.journal.probe();
        (probe.diagnostic.clone(), probe.source_opens)
    }
}

impl NativeFiles {
    pub fn open(
        gate: crate::admission_gate::AdmissionGate,
        channel_budget: Arc<ChannelContext>,
        profile: &Path,
        local_invitation: Option<Hash>,
    ) -> io::Result<Self> {
        Self::open_with_backend(gate, channel_budget, profile, local_invitation, None)
    }

    pub fn open_with_backend(
        gate: crate::admission_gate::AdmissionGate,
        channel_budget: Arc<ChannelContext>,
        profile: &Path,
        local_invitation: Option<Hash>,
        external_backend: Option<Arc<dyn ExternalFileTransferBackend>>,
    ) -> io::Result<Self> {
        let metadata_only = external_backend.is_some();
        let journal = journal::Journal::open_with_mode(profile, metadata_only)?;
        let tasks = FileTasks::with_quarantined_sends(journal.quarantined());
        let mut paused_sends = BTreeMap::new();
        for record in journal.restorable() {
            let (path, source_required) = match &record {
                journal::Record::Send {
                    checkpoint, source, ..
                } => {
                    let retained = RetainedSend {
                        original: source.clone(),
                        offer: checkpoint.identity.offer.clone(),
                        source: None,
                        commit_possible: checkpoint.commit_possible,
                    };
                    let source_required = !checkpoint.restart_required && retained.needs_source();
                    if !checkpoint.restart_required {
                        paused_sends.insert(retained.offer.id.clone(), retained);
                    }
                    (None, source_required)
                }
                journal::Record::Receive { location, .. } => {
                    (Some(location.path().to_owned()), false)
                }
                journal::Record::Saved { location, .. } => (Some(location.0.clone()), false),
                journal::Record::Sent(_) => (None, false),
                journal::Record::Cleared {
                    staging: Some((_, location)),
                    ..
                } => (Some(location.path().to_owned()), false),
                journal::Record::Cleared { staging: None, .. } => continue,
                journal::Record::Publishing {
                    checkpoint,
                    location,
                    ..
                } => {
                    // In Session 0 a publish intent is not proof that a file was saved.
                    tasks
                        .restore(
                            &journal::Record::Receive {
                                checkpoint: checkpoint.clone(),
                                location: location.clone(),
                            },
                            None,
                            false,
                        )
                        .map_err(io::Error::other)?;
                    continue;
                }
            };
            tasks
                .restore(&record, path, source_required)
                .map_err(io::Error::other)?;
        }
        Ok(Self {
            gate,
            local_invitation,
            access: Mutex::new(None),
            directory: Mutex::new(None),
            external_backend: Mutex::new(external_backend),
            clipboard_reads: Mutex::new(CancellationToken::new()),
            destinations: Default::default(),
            partials: Default::default(),
            paused_probes: Default::default(),
            access_changed: Default::default(),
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
    pub(crate) fn update_access(self: &Arc<Self>, access: crate::service_policy::ServiceAccess) {
        self.update_shared_access(Arc::new(access));
    }

    pub(crate) fn update_shared_access(
        self: &Arc<Self>,
        access: Arc<crate::service_policy::ServiceAccess>,
    ) {
        {
            let mut slot = self.access.lock().unwrap();
            let incoming_version = (access.auth.headers().len(), access.ledger.records().len());
            if let Some(current) = slot.as_ref() {
                let current_version =
                    (current.auth.headers().len(), current.ledger.records().len());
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
        self.paused_probes.lock().unwrap().clear();
        self.access_changed.notify_one();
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

    fn retained_receive_access(&self, peer: &str, guest_grant: Option<Hash>) -> bool {
        if self.stopped.load(Ordering::Acquire) {
            return false;
        }
        peer.parse().is_ok_and(|peer| {
            self.access.lock().unwrap().as_ref().is_some_and(|access| {
                access.can_receive(peer)
                    && match guest_grant {
                        Some(grant) => access.permits_file_guest(peer, grant),
                        None => access.member(access.local) && access.member(peer),
                    }
            })
        })
    }

    fn permits_guest_files(&self, peer: &str, grant: Hash) -> bool {
        peer.parse().is_ok_and(|peer| {
            self.access
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|access| access.permits_file_guest(peer, grant))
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
        self.channels
            .stop_receivers(FileError::AccessRevoked, |peer, purpose| {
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
        for (id, direction, peer, grant) in self.tasks.active_tasks() {
            if !self.permits(&peer, direction == "receive")
                || grant.is_some_and(|grant| !self.permits_guest_files(&peer, grant))
            {
                let _ = self.stop_task(&id, FileError::AccessRevoked);
            }
        }
    }
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn set_external_backend(&self, backend: Arc<dyn ExternalFileTransferBackend>) {
        *self.external_backend.lock().unwrap() = Some(backend);
    }

    pub(crate) fn has_external_backend(&self) -> bool {
        self.external_backend.lock().unwrap().is_some()
    }

    fn external_backend(&self) -> Option<Arc<dyn ExternalFileTransferBackend>> {
        self.external_backend.lock().unwrap().clone()
    }

    pub async fn enable(&self, setting: ReceiveDirectory) -> Result<(), FileError> {
        let generation = self.generation.load(Ordering::Acquire);
        if self.directory.lock().unwrap().is_some() {
            return Err(FileError::Busy);
        }
        let directory = if let Some(backend) = self.external_backend() {
            let requested = match &setting {
                ReceiveDirectory::Fixed(directory) => Some(directory.clone()),
                #[cfg(windows)]
                ReceiveDirectory::Downloads => None,
            };
            backend
                .set_receive_directory(requested)
                .await
                .map_err(|error| storage_error(error, FileError::SaveFailed))?
        } else {
            let folder = setting.clone();
            let directory = tokio::task::spawn_blocking(move || folder.resolve())
                .await
                .map_err(|_| FileError::SaveFailed)??;
            tokio::fs::create_dir_all(&directory)
                .await
                .map_err(|_| FileError::SaveFailed)?;
            let directory = tokio::fs::canonicalize(&directory)
                .await
                .map_err(|_| FileError::SaveFailed)?;
            if !tokio::fs::metadata(&directory)
                .await
                .is_ok_and(|meta| meta.is_dir())
            {
                return Err(FileError::SaveFailed);
            }
            directory
        };
        let setting = match setting {
            ReceiveDirectory::Fixed(_) => ReceiveDirectory::Fixed(directory),
            #[cfg(windows)]
            ReceiveDirectory::Downloads => ReceiveDirectory::Downloads,
        };
        self.install_receiver(setting, generation)
    }

    /// Restore a policy-authorized local binding during startup. Storage
    /// failure leaves receiving inactive and the saved intent untouched.
    #[cfg(target_os = "linux")]
    pub(crate) async fn restore_linux_receiver(&self, path: PathBuf) -> Result<(), FileError> {
        if self.has_external_backend() {
            return Err(FileError::ServiceDisabled);
        }
        let generation = self.generation.load(Ordering::Acquire);
        let directory = path.clone();
        let checked = tokio::task::spawn_blocking(move || {
            crate::native_files::check_pinned_receive_directory(&directory)
        })
        .await
        .map_err(|_| FileError::SaveFailed)?;
        if let Err(error) = checked {
            tracing::warn!(directory = %path.display(), %error, "saved file receive folder unavailable; receiving is inactive");
            return Ok(());
        }
        self.install_receiver(ReceiveDirectory::Fixed(path), generation)
    }

    fn install_receiver(
        &self,
        setting: ReceiveDirectory,
        generation: u64,
    ) -> Result<(), FileError> {
        let mut active = self.directory.lock().unwrap();
        if active.is_some() || generation != self.generation.load(Ordering::Acquire) {
            return Err(FileError::Busy);
        }
        *active = Some(setting);
        self.generation.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    pub fn receive_directory(&self) -> Result<Option<PathBuf>, FileError> {
        if let Some(backend) = self.external_backend() {
            return backend
                .receive_directory()
                .map_err(|error| storage_error(error, FileError::SaveFailed))?
                .map(Some)
                .ok_or(FileError::SaveFailed);
        }
        let setting = self.directory.lock().unwrap().clone();
        setting.map(|directory| directory.resolve()).transpose()
    }

    /// Install a prepared, committed directory for new tasks without enabling
    /// a disabled receiver or moving any existing partials and saved files.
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
        let code = if connection.is_member() {
            channel::member_stop_code(code)
        } else {
            code
        };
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
            if self
                .tasks
                .status_for(&id)
                .is_some_and(|task| task.state == file_transfer::FileState::Paused)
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
            self.mark_companion_cleanup_pending(&id);
            self.partials.lock().await.remove(&id);
        }
    }

    pub(crate) fn configured_enabled(&self) -> bool {
        self.directory.lock().unwrap().is_some()
    }

    /// External storage can detach without changing the configured receiver.
    /// Derive the declaration from the backend, never from the previous
    /// declaration, so reattachment can advertise Files again.
    pub(crate) fn external_receive_enabled(&self) -> Option<bool> {
        self.external_backend().map(|backend| {
            self.configured_enabled()
                && backend.attachment_id().is_some()
                && matches!(backend.receive_directory(), Ok(Some(_)))
        })
    }

    pub fn enabled(&self) -> bool {
        self.external_receive_enabled()
            .unwrap_or_else(|| self.configured_enabled())
            && self.provider_declared_enabled()
    }

    /// Take the live Files authority for a clipboard body read. Deactivation
    /// invalidates the returned token before another enable can take effect.
    pub(crate) fn clipboard_read_authority(&self) -> Option<CancellationToken> {
        if self.external_receive_enabled() == Some(false) {
            return None;
        }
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

    #[cfg(windows)]
    pub(crate) fn saved_cli_file(&self, id: &str, receipt: &FileReceipt) -> Option<PathBuf> {
        let task = self.tasks.status_for(id)?;
        (id == receipt.id
            && task.direction == "receive"
            && !task.directory
            && task.receipt.as_ref() == Some(receipt))
        .then_some(task.local_path)
        .flatten()
    }

    pub fn abandon(&self, id: &str) -> Result<(), FileError> {
        let removal = self.tasks.begin_removal(id, None, false)?;
        self.journal.remove(id)?;
        self.paused_sends.lock().unwrap().remove(id);
        // The reservation excludes the next resume. The worker may still
        // be publishing its final snapshot into the share.
        if let Some(status) = self.tasks.status_for(id) {
            self.shares.remove_task(status);
        }
        removal.finish();
        Ok(())
    }

    pub async fn clear_receive(
        self: &Arc<Self>,
        id: &str,
        original: Option<&file_transfer::TaskIdentity>,
    ) -> Result<(), FileError> {
        let (done, result) = tokio::sync::oneshot::channel();
        let service = self.clone();
        let id = id.to_owned();
        let original = original.cloned();
        self.track_job(tokio::spawn(async move {
            let _ = done.send(service.remove_receive(&id, original.as_ref()).await);
        }));
        result.await.map_err(|_| FileError::Interrupted)?
    }

    async fn remove_receive(
        &self,
        id: &str,
        original: Option<&file_transfer::TaskIdentity>,
    ) -> Result<(), FileError> {
        let removal = self.tasks.begin_receive_removal(id, original)?;
        if original.is_some_and(|task| !self.retained_receive_access(&task.peer, task.guest_grant))
        {
            return Err(FileError::AccessRevoked);
        }
        let partial = self.partials.lock().await.remove(id);
        // Keep the reservation until storage and deletion intent settle.
        let outcome = async {
            if let Some(partial) = partial {
                let mut file = partial.lock().await;
                if matches!(
                    file.sink.adapter,
                    ReceiveAdapter::External(_) | ReceiveAdapter::Companion { .. }
                ) {
                    return file.sink.discard().await;
                }
            }
            if let Some(backend) = self.external_backend() {
                if let Some((checkpoint, directory)) = self
                    .journal
                    .ordered({
                        let task = id.to_owned();
                        move |journal| journal.begin_companion_cleanup(&task)
                    })
                    .await?
                {
                    backend
                        .cleanup_partial_at(id, &directory)
                        .await
                        .map_err(|error| storage_error(error, FileError::SaveFailed))?;
                    self.journal
                        .commit(journal::Record::Cleared {
                            identity: checkpoint.identity,
                            staging: None,
                        })
                        .await?;
                } else {
                    self.journal
                        .ordered({
                            let task = id.to_owned();
                            move |journal| journal.begin_legacy_cleanup(&task)
                        })
                        .await?;
                    self.recover_legacy_intent(&*backend, id).await?;
                }
                return Ok(());
            }
            let task = id.to_owned();
            self.journal
                .ordered(move |journal| journal.clear_partial(&task))
                .await
        }
        .await;
        if let Err(reason) = outcome {
            self.tasks.update(id, |status| status.error = Some(reason));
            return Err(reason);
        }
        if self
            .tasks
            .status_for(id)
            .is_none_or(|task| task.receipt.is_none())
        {
            removal.finish();
        }
        Ok(())
    }

    async fn recover_legacy_intent(
        &self,
        backend: &dyn ExternalFileTransferBackend,
        id: &str,
    ) -> Result<(), FileError> {
        let Some((record, entries)) = self
            .journal
            .ordered({
                let task = id.to_owned();
                move |journal| journal.legacy_recovery_data(&task)
            })
            .await?
        else {
            return Ok(());
        };
        let wire = serde_json::to_value(&record).map_err(|_| FileError::SaveFailed)?;
        if !backend
            .recover_legacy(id, wire, &entries)
            .await
            .map_err(|error| storage_error(error, FileError::SaveFailed))?
        {
            if let journal::Record::Publishing {
                checkpoint,
                location,
                ..
            } = record
            {
                self.journal
                    .commit(journal::Record::Receive {
                        checkpoint,
                        location,
                    })
                    .await?;
            }
            return Err(FileError::Paused);
        }
        match record {
            journal::Record::Publishing {
                checkpoint,
                receipt,
                destination,
                ..
            } => {
                self.journal
                    .commit(journal::Record::Saved {
                        identity: checkpoint.identity,
                        receipt: receipt.clone(),
                        location: destination.clone(),
                    })
                    .await?;
                self.tasks.update(id, |status| {
                    status.bytes = receipt.size;
                    status.state = file_transfer::FileState::Complete;
                    status.error = None;
                    status.local_path = Some(destination.0);
                    status.receipt = Some(receipt);
                });
                Ok(())
            }
            journal::Record::Cleared { identity, .. } => {
                self.journal
                    .commit(journal::Record::Cleared {
                        identity,
                        staging: None,
                    })
                    .await
            }
            _ => Err(FileError::UnknownTask),
        }
    }

    pub(crate) async fn reconcile_companion_storage(self: &Arc<Self>) {
        if let Some(backend) = self.external_backend() {
            for id in self.journal.legacy_intents() {
                if let Ok(removal) = self.tasks.begin_removal(&id, None, true)
                    && self.recover_legacy_intent(&*backend, &id).await.is_ok()
                    && self
                        .tasks
                        .status_for(&id)
                        .is_some_and(|task| task.receipt.is_none())
                {
                    removal.finish();
                }
            }
        }
        for task in self.tasks.paused_receives() {
            if let Err(error) = self
                .recover_companion_receipt(&task.offer, &task.peer, task.guest_grant)
                .await
            {
                tracing::debug!(task = %task.offer.id, ?error, "companion publication reconciliation deferred");
            }
        }
        for id in self.journal.pending_companion_cleanup() {
            if let Err(error) = self.remove_receive(&id, None).await {
                tracing::debug!(task = %id, ?error, "companion partial cleanup still pending");
            }
        }
    }

    async fn recover_native_receipt(
        &self,
        offer: &FileOffer,
        peer: &str,
        guest_grant: Option<Hash>,
    ) -> Result<(), FileError> {
        let id = &offer.id;
        let Some(journal::Record::Publishing {
            checkpoint,
            location,
            receipt,
            destination,
        }) = self.journal.publishing(id)
        else {
            return Ok(());
        };
        let original = &checkpoint.identity;
        if original.offer != *offer || original.peer != peer || original.guest_grant != guest_grant
        {
            return Ok(());
        }
        let _reservation = self.tasks.begin_receive_removal(id, Some(original))?;
        let target = destination.0.clone();
        let size = receipt.size;
        self.journal
            .ordered(move |_| journal::confirm_publication(&location, &target, size))
            .await?;
        self.journal
            .commit(journal::Record::Saved {
                identity: checkpoint.identity,
                receipt: receipt.clone(),
                location: destination.clone(),
            })
            .await?;
        // The removal reservation still excludes any new owner. Finish also
        // advances the receipt cursor watched by the Downloads worker.
        self.tasks
            .update(id, |status| status.local_path = Some(destination.0));
        self.tasks.finish(id, &Ok(receipt));
        Ok(())
    }

    async fn recover_companion_receipt(
        &self,
        offer: &FileOffer,
        peer: &str,
        guest_grant: Option<Hash>,
    ) -> Result<(), FileError> {
        let id = &offer.id;
        let Some(backend) = self.external_backend() else {
            return Ok(());
        };
        let Some((checkpoint, directory)) = self.journal.completed_companion_checkpoint(id) else {
            return Ok(());
        };
        let original = &checkpoint.identity;
        if original.offer != *offer || original.peer != peer || original.guest_grant != guest_grant
        {
            return Ok(());
        }
        // Exclude peer resume and manual cleanup while the companion checks the
        // object identity pinned in its pre-rename publication intent.
        let _reservation = self.tasks.begin_receive_removal(id, Some(original))?;
        if let Some(path) = backend
            .lookup_published(&checkpoint.identity.offer, &directory)
            .await
            .map_err(|error| storage_error(error, FileError::SaveFailed))?
        {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or(FileError::SaveFailed)?;
            let receipt = checkpoint.receipt(name.to_owned());
            self.journal
                .commit(journal::Record::Saved {
                    identity: checkpoint.identity,
                    receipt: receipt.clone(),
                    location: journal::StoredPath(path.clone()),
                })
                .await?;
            self.partials.lock().await.remove(id);
            self.tasks.update(id, |status| {
                status.bytes = receipt.size;
                status.state = file_transfer::FileState::Complete;
                status.error = None;
                status.local_path = Some(path);
                status.receipt = Some(receipt);
            });
        }
        Ok(())
    }

    fn mark_companion_cleanup_pending(&self, id: &str) {
        if self.journal.companion_cleanup_pending(id) {
            self.tasks.update(id, |status| {
                status.state = file_transfer::FileState::Paused;
                status.error = Some(FileError::SaveFailed);
            });
        }
    }

    async fn forget_cleared(&self, original: &file_transfer::TaskIdentity) {
        let state = self
            .journal
            .cleanup(&original.offer, &original.peer, original.guest_grant);
        if matches!(state, file_transfer::ReceiveCleanup::Cleared) {
            let id = original.offer.id.clone();
            let _ = self
                .journal
                .ordered(move |journal| journal.forget_cleared(&id))
                .await;
        }
    }

    pub(crate) async fn reconcile_receives(self: &Arc<Self>, resources: &Arc<ResourceEndpoint>) {
        use futures_util::{StreamExt, stream};
        let mut paused = self.tasks.paused_receives();
        {
            let now = tokio::time::Instant::now();
            let mut retries = self.paused_probes.lock().unwrap();
            retries.retain(|id, _| paused.iter().any(|task| task.offer.id == *id));
            paused.retain(|task| {
                let (at, attempts) = retries.entry(task.offer.id.clone()).or_insert((now, 0));
                if *at > now {
                    return false;
                }
                *at = now + Duration::from_secs(10 << (*attempts).min(4));
                *attempts = attempts.saturating_add(1);
                true
            });
        }
        let tasks = paused.into_iter().map(|task| (task, false)).chain(
            self.journal
                .cleared_tasks()
                .into_iter()
                .map(|task| (task, true)),
        );
        stream::iter(tasks)
            .for_each_concurrent(ACTIVE_TASKS, |(original, cleared)| async move {
                let task = &original.offer.id;
                if !cleared
                    && self.external_backend().is_none()
                    && self.journal.publishing(task).is_some()
                {
                    // A publication owes local durability, not sender retention.
                    // Never schedule it for partial cleanup.
                    if let Err(error) = self
                        .recover_native_receipt(
                            &original.offer,
                            &original.peer,
                            original.guest_grant,
                        )
                        .await
                    {
                        tracing::debug!(task, ?error, "file publication reconciliation deferred");
                    }
                    return;
                }
                let Ok(target) = original.peer.parse() else {
                    return;
                };
                let released =
                    file_transfer::sender_released(&original, Duration::from_secs(8), |deadline| {
                        self.open_file_for(
                            resources.clone(),
                            EndpointAddr::new(target),
                            deadline,
                            Purpose::CheckSender,
                            FileScope::Original(original.guest_grant),
                        )
                    });
                file_transfer::reconcile_retained_receive(
                    || self.retained_receive_access(&original.peer, original.guest_grant),
                    released,
                    (!cleared).then_some(self.clear_receive(task, Some(&original))),
                    self.forget_cleared(&original),
                )
                .await;
            })
            .await;
    }

    pub fn cancel(self: &Arc<Self>, id: &str) -> Result<bool, FileError> {
        self.stop_task(id, FileError::Cancelled)
    }

    fn stop_task(self: &Arc<Self>, id: &str, reason: FileError) -> Result<bool, FileError> {
        let action = self.tasks.stop_for_host(id, reason)?;
        if action == file_transfer::FileStop::DiscardPartial {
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
                    service.mark_companion_cleanup_pending(&id);
                    service.partials.lock().await.remove(&id);
                }
            }));
        }
        Ok(action != file_transfer::FileStop::Unchanged)
    }

    pub(crate) async fn wait_for_partial_expiry(&self) {
        loop {
            let revision = self.tasks.revision();
            let partials = self.partials.lock().await;
            let next = self
                .tasks
                .interrupted_deadlines()
                .into_iter()
                .filter(|(id, _)| partials.contains_key(id))
                .map(|(_, at)| at)
                .min();
            drop(partials);
            if let Some(at) = next {
                tokio::select! {
                    _ = tokio::time::sleep_until(at) => return,
                    _ = self.tasks.changed_since(revision) => {}
                }
            } else {
                self.tasks.changed_since(revision).await;
            }
        }
    }

    pub(crate) async fn wait_for_reconciliation(&self) {
        loop {
            let revision = self.tasks.revision();
            let paused = self.tasks.paused_receives();
            let next = {
                let retries = self.paused_probes.lock().unwrap();
                paused
                    .iter()
                    .map(|task| {
                        retries
                            .get(&task.offer.id)
                            .map(|&(at, _)| at)
                            .unwrap_or_else(tokio::time::Instant::now)
                    })
                    .min()
            };
            tokio::select! {
                _ = self.access_changed.notified() => {}
                _ = self.journal.wait_for_probe() => return,
                _ = async { if let Some(at) = next { tokio::time::sleep_until(at).await; } }, if next.is_some() => return,
                _ = self.tasks.changed_since(revision) => {}
            }
        }
    }

    pub(crate) async fn expire_partials(&self) {
        let now = n0_future::time::Instant::now();
        for (id, deadline) in self.tasks.interrupted_deadlines() {
            if deadline > now {
                continue;
            }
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
                    self.mark_companion_cleanup_pending(&id);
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
        self.bind_drop_storage(peer, selection, DropDestination::Local(directory))
    }

    #[cfg(any(windows, test))]
    pub(crate) fn bind_companion_destination(
        self: &Arc<Self>,
        peer: &str,
        selection: &DragSelection,
        storage: Arc<dyn DropDestinationStorage>,
    ) -> Result<DestinationBinding, FileError> {
        self.bind_drop_storage(peer, selection, DropDestination::Companion(storage))
    }

    #[cfg(any(windows, test))]
    fn bind_drop_storage(
        self: &Arc<Self>,
        peer: &str,
        selection: &DragSelection,
        destination: DropDestination,
    ) -> Result<DestinationBinding, FileError> {
        let directory_setting = self.directory.lock().unwrap();
        if directory_setting.is_none() || !self.permits(peer, true) || !self.member_pair(peer) {
            return Err(FileError::Rejected);
        }
        if !selection.valid() {
            return Err(FileError::InvalidFile);
        }
        if let DropDestination::Local(directory) = &destination {
            if self.external_backend().is_some() {
                return Err(FileError::Rejected);
            }
            if !directory.is_absolute() || !directory.is_dir() {
                return Err(FileError::InvalidFile);
            }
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
            destination,
            cancel: Default::default(),
        });
        destinations.insert(selection.id().to_owned(), target.clone());
        Ok(DestinationBinding {
            files: self.clone(),
            target,
        })
    }

    /// Only private, sealed staging can bypass source_digest. Reselection
    /// for resume continues to verify the entire candidate.
    pub(crate) fn start_sealed_file(
        self: &Arc<Self>,
        resources: Arc<ResourceEndpoint>,
        address: EndpointAddr,
        name: String,
        upload: crate::spool_file::SealedUpload,
    ) -> Result<(String, file_transfer::SendAttempt), FileError> {
        let (size, digest) = upload.metadata();
        let task = Self::send_task(&address.id.to_string(), name, size)?;
        let offer = FileOffer {
            selected_destination: false,
            tree_entries: None,
            id: task.id.clone(),
            name: task.name.clone(),
            size,
            sha256: digest.to_owned(),
        };
        offer.validate()?;
        let mut jobs = self.jobs.lock().unwrap();
        self.check_send(&task.peer)?;
        let (cancel, attempt) = self.tasks.begin_send_attempt(task.clone())?;
        let source = SealedReader(Arc::new(Mutex::new(upload.into_reader())));
        let retained = RetainedSend {
            original: journal::Source {
                address,
                path: None,
                blake3: None,
            },
            offer,
            source: Some(PreparedSource::Local(Outgoing::File(Box::new(source)))),
            commit_possible: false,
        };
        let service = self.clone();
        let id = task.id.clone();
        jobs.retain(|job| !job.is_finished());
        jobs.push(tokio::spawn(async move {
            let result = service
                .send_prepared(resources, retained, cancel, false)
                .await;
            service.tasks.finish(&task.id, &result);
        }));
        Ok((id, attempt))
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
        if path.is_some() && self.has_external_backend() {
            return Err(FileError::ServiceDisabled);
        }
        let task = Self::send_task(&address.id.to_string(), name, size)?;
        let id = task.id.clone();
        let cancel = self.begin_send(&task)?;
        let service = self.clone();
        let job = tokio::spawn(async move {
            let result = service
                .send_registered(
                    resources,
                    address,
                    &task,
                    SendSource::Local {
                        path,
                        source: Outgoing::File(source),
                    },
                    cancel,
                    false,
                )
                .await;
            service.tasks.finish(&task.id, &result);
        });
        self.track_job(job);
        Ok(id)
    }

    fn send_task(peer: &str, name: String, size: u64) -> Result<FileTaskStatus, FileError> {
        // The source can be a private staging file with an unrelated name.
        // Validate the portable offer basename before admitting the task.
        if !file_transfer::is_basename(&name)
            || name.encode_utf16().count() > file_transfer::MAX_BASENAME
        {
            return Err(FileError::InvalidFile);
        }
        Ok(FileTaskStatus::new(
            Self::new_task_id(),
            "send",
            peer.into(),
            name,
            size,
        ))
    }

    pub(crate) fn new_task_id() -> String {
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
        address: EndpointAddr,
        task: &FileTaskStatus,
        source: SendSource<impl FileSource + Send + 'static>,
        cancel: CancellationToken,
        selected_destination: bool,
    ) -> Result<FileReceipt, FileError> {
        let work = async {
            let (mut source, path) = match source {
                SendSource::Local { path, source } => (
                    PreparedSource::Local(owned_source(source)),
                    path.map(journal::StoredPath),
                ),
                SendSource::Companion(source) => {
                    (self.open_companion_source(task, source).await?, None)
                }
            };
            let (offer, blake3) = self
                .prepare_offer(task, &mut source, selected_destination)
                .await?;
            Ok(RetainedSend {
                original: journal::Source {
                    address,
                    path,
                    blake3,
                },
                offer,
                source: Some(source),
                commit_possible: false,
            })
        };
        tokio::select! { biased;
            _ = cancel.cancelled() => Err(self.tasks.stop_reason(&task.id)),
            result = work => self.send_prepared(resources, result?, cancel, false).await,
        }
    }

    async fn prepare_offer(
        &self,
        task: &FileTaskStatus,
        source: &mut PreparedSource,
        selected_destination: bool,
    ) -> Result<(FileOffer, Option<[u8; 32]>), FileError> {
        let (tree_entries, sha256, blake3) = match source {
            PreparedSource::Local(Outgoing::File(file)) => (
                None,
                file_transfer::source_digest(file, task.size).await?,
                None,
            ),
            PreparedSource::Local(Outgoing::Directory(tree)) => {
                if !self.member_pair(&task.peer) {
                    return Err(FileError::Rejected);
                }
                (Some(tree.count()), tree.prepare().await?, None)
            }
            PreparedSource::CompanionFile(file) => {
                let (sha, blake3) = companion_file_digests(file.as_mut(), task.size).await?;
                (None, sha, Some(blake3))
            }
            PreparedSource::CompanionTree(tree) => {
                (Some(tree.entries.len() as u64), tree.digest().await?, None)
            }
        };
        Ok((
            FileOffer {
                selected_destination,
                tree_entries,
                id: task.id.clone(),
                name: task.name.clone(),
                size: task.size,
                sha256,
            },
            blake3,
        ))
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
            journal: &self.journal,
            source: &retained.original,
            durable: Arc::new(AtomicBool::new(resume)),
            commit_possible: Arc::new(AtomicBool::new(retained.commit_possible)),
        };
        let result = {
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
                    async move {
                        service
                            .open_file_for(resources, address, deadline, Purpose::Transfer, scope)
                            .await
                    }
                },
                retained.source.as_mut().expect("checked upload source"),
                Some(&journal),
            );
            tokio::select! { biased;
                _ = cancel.cancelled() => {
                    // A cancelled waiter may have already dispatched the ready
                    // or finishing fence. Observe its result before settlement.
                    self.journal.ordered(|_| Ok(())).await?;
                    Err(self.tasks.send_stop_reason(&id, journal.commit_possible.load(Ordering::Acquire)))
                },
                result = work => result,
            }
        };
        retained.commit_possible = journal.commit_possible.load(Ordering::Acquire);
        let durable = journal.durable.load(Ordering::Acquire);
        self.settle_send(retained, durable, result).await
    }

    async fn settle_send(
        &self,
        retained: RetainedSend,
        durable: bool,
        mut result: Result<FileReceipt, FileError>,
    ) -> Result<FileReceipt, FileError> {
        let id = retained.offer.id.clone();
        match self
            .tasks
            .after_send(
                &retained.offer,
                self.stopped.load(Ordering::Acquire),
                durable,
                retained.commit_possible,
                &mut result,
                &self.journal,
            )
            .await?
        {
            file_transfer::AfterSend::Keep(checkpoint) => {
                if let Some(checkpoint) = checkpoint {
                    self.journal
                        .commit(journal::Record::Send {
                            checkpoint,
                            source: retained.original.clone(),
                        })
                        .await?;
                }
                self.paused_sends.lock().unwrap().insert(id, retained);
            }
            file_transfer::AfterSend::RestartRequired(checkpoint) => {
                // Keep identity in FileTasks, never a live source or reopenable path.
                let mut source = retained.original;
                drop(retained.source);
                source.path = None;
                source.blake3 = None;
                if let Some(checkpoint) = checkpoint
                    && let Err(error) = self
                        .journal
                        .commit(journal::Record::Send { checkpoint, source })
                        .await
                {
                    use file_transfer::ReceiptJournal;
                    self.journal
                        .diagnostic(&id, "persist restart verdict", error);
                }
            }
            file_transfer::AfterSend::Remove => self.journal.remove_async(&id).await?,
            file_transfer::AfterSend::Done => {}
        }
        result
    }

    async fn open_companion_source(
        &self,
        task: &FileTaskStatus,
        source: CompanionSource,
    ) -> Result<PreparedSource, FileError> {
        if let Some(count) = source.tree_entries {
            if !self.member_pair(&task.peer) {
                return Err(FileError::Rejected);
            }
            let upload =
                CompanionTreeUpload::prepare(source.reader, source.index, count, task.size).await?;
            Ok(PreparedSource::CompanionTree(upload))
        } else {
            Ok(PreparedSource::CompanionFile(source.reader.open(
                source.index,
                None,
                task.size,
            )))
        }
    }

    async fn recover_source(
        &self,
        task: &FileTaskStatus,
        retained: &mut RetainedSend,
        recovery: SendRecovery,
    ) -> Result<(), FileError> {
        #[cfg(feature = "nat-lab-test-hooks")]
        {
            self.journal.probe().source_opens += 1;
        }
        let recovery = match recovery {
            SendRecovery::Original if retained.source.is_none() => {
                let path = retained
                    .original
                    .path
                    .as_ref()
                    .ok_or(FileError::SourceFailed)?;
                SendRecovery::Path(path.0.clone())
            }
            other => other,
        };
        // Keep the old source and journal binding intact until the whole offer matches.
        let mut candidate = match recovery {
            SendRecovery::CheckResult => unreachable!("receipt checks never resume an upload"),
            SendRecovery::Original => None,
            SendRecovery::Companion { descriptor, source } => {
                retained.check_selection(descriptor.size, descriptor.tree_entries)?;
                let source = CompanionSource {
                    reader: source,
                    index: 0,
                    tree_entries: descriptor.tree_entries,
                };
                Some((None, self.open_companion_source(task, source).await?))
            }
            SendRecovery::Staged { size, source } => {
                retained.check_selection(size, None)?;
                Some((None, PreparedSource::Local(Outgoing::File(source))))
            }
            SendRecovery::Path(path) => {
                if self.has_external_backend() {
                    // A bare user path cannot stand in for a Conn #4 approval.
                    return Err(FileError::SourceFailed);
                }
                let (path, size, source) = if retained.offer.tree_entries.is_some() {
                    let root = tokio::task::spawn_blocking(move || Root::select(path))
                        .await
                        .map_err(|_| FileError::SourceFailed)?
                        .map_err(|_| FileError::SourceFailed)?;
                    (
                        root.path,
                        root.size,
                        root.source.map_err(|_| FileError::SourceFailed)?,
                    )
                } else {
                    let file = FileSelection::open(path)
                        .await
                        .map_err(|_| FileError::SourceFailed)?;
                    (file.path, file.size, Outgoing::File(file.source))
                };
                let tree_entries = match &source {
                    Outgoing::File(_) => None,
                    Outgoing::Directory(tree) => Some(tree.count()),
                };
                retained.check_selection(size, tree_entries)?;
                Some((
                    Some(journal::StoredPath(path)),
                    PreparedSource::Local(owned_source(source)),
                ))
            }
        };
        let source = match &mut candidate {
            Some((_, source)) => source,
            None => retained.source.as_mut().ok_or(FileError::SourceFailed)?,
        };
        match source {
            PreparedSource::Local(Outgoing::File(file)) | PreparedSource::CompanionFile(file) => {
                file_transfer::verify_reselection(
                    &retained.offer,
                    retained.original.blake3,
                    file.as_mut(),
                    task.size,
                )
                .await?;
            }
            PreparedSource::Local(Outgoing::Directory(_)) | PreparedSource::CompanionTree(_) => {
                let (offer, blake3) = self
                    .prepare_offer(task, source, retained.offer.selected_destination)
                    .await?;
                if offer != retained.offer || blake3 != retained.original.blake3 {
                    return Err(FileError::IntegrityMismatch);
                }
            }
        }
        if let Some((path, source)) = candidate {
            retained.original.path = path;
            retained.source = Some(source);
        }
        Ok(())
    }

    pub(crate) fn continue_send(
        self: &Arc<Self>,
        resources: Arc<ResourceEndpoint>,
        id: &str,
        recovery: SendRecovery,
    ) -> Result<file_transfer::SendAttempt, FileError> {
        let mut jobs = self.jobs.lock().unwrap();
        let status = self.tasks.status_for(id).ok_or(FileError::UnknownTask)?;
        self.check_send(&status.peer)?;
        if status.direction == "send" && status.error == Some(FileError::RestartRequired) {
            return Err(FileError::RestartRequired);
        }
        let (retained, cancel, attempt) = {
            let mut paused = self.paused_sends.lock().unwrap();
            if !paused.contains_key(id) {
                return Err(FileError::UnknownTask);
            }
            let (cancel, attempt) = self.tasks.begin_resume_attempt(id)?;
            let task = paused.remove(id).expect("owned paused file source");
            (task, cancel, attempt)
        };
        if let Some(current) = self.tasks.status_for(id) {
            self.shares.update_task(current);
        }
        let service = self.clone();
        jobs.retain(|job| !job.is_finished());
        jobs.push(tokio::spawn(async move {
            let result = service
                .resume_registered(resources, &status, retained, recovery, cancel)
                .await;
            if let Some(status) =
                service
                    .tasks
                    .finish_with(&status.id, &result, FileTaskStatus::clone)
            {
                service.shares.update_task(status);
            }
        }));
        Ok(attempt)
    }

    async fn resume_registered(
        self: &Arc<Self>,
        resources: Arc<ResourceEndpoint>,
        status: &FileTaskStatus,
        mut retained: RetainedSend,
        recovery: SendRecovery,
        cancel: CancellationToken,
    ) -> Result<FileReceipt, FileError> {
        use file_transfer::ContinueFrom;
        let id = &status.id;
        let outcome = self
            .tasks
            .check_saved_before_resume(
                &retained.offer,
                crate::connection_budget::DEFAULT,
                retained.commit_possible,
                matches!(recovery, SendRecovery::CheckResult),
                &cancel,
                |deadline| {
                    self.open_file_for(
                        resources.clone(),
                        retained.original.address.clone(),
                        deadline,
                        Purpose::Transfer,
                        self.tasks.send_scope(id),
                    )
                },
            )
            .await;
        let reason = match outcome {
            ContinueFrom::Finish(result) => return self.settle_send(retained, true, result).await,
            ContinueFrom::RestartRequired => {
                // Both the explicit check and a late Resume refusal go through
                // after_send, including the durable metadata-only transition.
                retained.commit_possible = false;
                return self
                    .settle_send(retained, true, Err(FileError::Paused))
                    .await;
            }
            ContinueFrom::Unconfirmed => FileError::ResultUnconfirmed,
            ContinueFrom::Partial => {
                retained.commit_possible = false;
                self.tasks.update(id, |status| {
                    status.can_check_saved = false;
                    if retained.needs_source() {
                        status.error = Some(FileError::SourceFailed);
                    }
                });
                FileError::Paused
            }
            ContinueFrom::Resume => {
                retained.commit_possible = false;
                self.tasks.update(id, |status| {
                    status.can_check_saved = false;
                    status.state = file_transfer::FileState::Preparing;
                });
                let checked = tokio::select! { biased;
                    _ = cancel.cancelled() => Err(self.tasks.stop_reason(id)),
                    result = self.recover_source(status, &mut retained, recovery) => result,
                };
                match checked {
                    Ok(()) => return self.send_prepared(resources, retained, cancel, true).await,
                    Err(reason)
                        if cancel.is_cancelled() && !self.stopped.load(Ordering::Acquire) =>
                    {
                        self.journal.remove_async(id).await?;
                        return Err(reason);
                    }
                    Err(reason) => self.tasks.update(id, |task| task.error = Some(reason)),
                }
                FileError::Paused
            }
        };
        self.paused_sends
            .lock()
            .unwrap()
            .insert(id.clone(), retained);
        Err(reason)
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
        let deadline = resources.contact_deadline();
        let contact = resources
            .dial_service_until(address.clone(), MemberService::FileChannel, deadline)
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
            Purpose::CheckSender if self.stopped.load(Ordering::Acquire) => {
                Err(FileError::ServiceDisabled)
            }
            Purpose::CheckSender if self.permits(peer, true) => Ok(()),
            Purpose::CheckSender => Err(FileError::Rejected),
        }
    }

    async fn open_file_for(
        self: &Arc<Self>,
        resources: Arc<ResourceEndpoint>,
        address: EndpointAddr,
        deadline: n0_future::time::Instant,
        purpose: Purpose,
        scope: FileScope,
    ) -> Result<
        (
            SendStream<FileFlow<ServiceTransport>>,
            file_transfer::FileStream,
        ),
        FileError,
    > {
        // The queue, dial and initial handshake spend one contact budget.
        // On Ready loss channel::open may shorten it further, never extend it.
        let deadline = deadline.min(resources.contact_deadline());
        if crate::connection_budget::remaining_at(deadline, n0_future::time::Instant::now())
            .is_none()
        {
            return Err(FileError::Interrupted);
        }
        tokio::time::timeout_at(deadline, async {
            let peer = address.id.to_string();
            self.authorize_file_contact(&peer, purpose)?;
            let (flow, stream, guest_grant) = if self.member_pair(&peer) {
                scope.require(None)?;
                let contact = resources
                    .dial_service_until(address.clone(), MemberService::FileChannel, deadline)
                    .await
                    .map_err(file_contact_error)?;
                let initial = contact
                    .channel(MemberService::FileChannel, None)
                    .await
                    .map_err(file_contact_error)?;
                let owner = self.clone();
                let (flow, stream) = channel::open(
                    initial,
                    self.channel_budget.clone(),
                    deadline,
                    purpose,
                    move |at, previous| {
                        let resources = resources.clone();
                        let address = address.clone();
                        let owner = owner.clone();
                        let peer = peer.clone();
                        async move {
                            owner
                                .authorize_file_contact(&peer, purpose)
                                .map_err(|_| FileError::AccessRevoked)?;
                            resources
                                .reconnect_channel(
                                    address,
                                    MemberService::FileChannel,
                                    at,
                                    &previous,
                                )
                                .await
                        }
                    },
                )
                .await?;
                (flow, stream, None)
            } else {
                // The resource owner coalesces establishment. Stream credit and
                // guest admission are independent per caller under its own budget.
                let connection = self
                    .dials
                    .connect_until(&resources, address, MemberService::Files, deadline)
                    .await
                    .map_err(file_contact_error)?;
                let mut stream = connection.stream(true).await.map_err(|error| {
                    connection
                        .peer_error()
                        .unwrap_or_else(|| file_transfer::wire(error))
                })?;
                let guest_grant = file_transfer::open_guest_files(
                    &mut stream,
                    self.local_invitation,
                    scope,
                    |grant| self.permits_guest_files(&peer, grant),
                )
                .await?;
                (
                    FileFlow::Scoped(connection),
                    file_transfer::FileStream::from_data(stream),
                    Some(guest_grant),
                )
            };
            Ok((
                SendStream::new(flow, guest_grant, |flow| {
                    if let FileFlow::Scoped(connection) = flow {
                        connection.end(b"file send ended");
                    }
                }),
                stream,
            ))
        })
        .await
        .map_err(|_| FileError::Interrupted)?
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
        self.paused_probes.lock().unwrap().remove(&offer.id);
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
        let external_backend = self.external_backend();
        if retained_only {
            let (checkpoint, location) = self
                .journal
                .receive(&offer.id)
                .ok_or(FileError::UnknownTask)?;
            if checkpoint.identity.offer != *offer || checkpoint.identity.peer != peer {
                return Err(FileError::Rejected);
            }
            drop(partials);
            let (adapter, hash, entries) = match location {
                journal::Location::Companion { directory } => {
                    let backend = external_backend.ok_or(FileError::ServiceDisabled)?;
                    let attachment_id =
                        backend.attachment_id().ok_or(FileError::ServiceDisabled)?;
                    let manifest = self.journal.tree(&offer.id);
                    let last =
                        checkpoint.next_entry - u64::from(checkpoint.current_offset.is_none());
                    let entries = if offer.tree_entries.is_some() {
                        manifest.entries(last, cancel).await?
                    } else {
                        Vec::new()
                    };
                    let (sink, hash) = backend
                        .reopen_inbound(&checkpoint, &directory.0, &entries)
                        .await
                        .map_err(|error| storage_error(error, FileError::SaveFailed))?;
                    (
                        ReceiveAdapter::Companion {
                            sink,
                            directory: directory.0,
                            attachment_id,
                            backend,
                        },
                        hash,
                        entries,
                    )
                }
                _ if external_backend.is_some() => return Err(FileError::ServiceDisabled),
                journal::Location::File { path, identity } => {
                    let (sink, hash) = NativeSink::reopen(path.0, identity, &checkpoint).await?;
                    (ReceiveAdapter::File(sink), hash, Vec::new())
                }
                journal::Location::Tree { path, identity } => {
                    let (sink, hash, entries) = TreeSink::reopen(
                        path.0,
                        identity,
                        self.journal.tree(&offer.id),
                        &checkpoint,
                    )
                    .await?;
                    (ReceiveAdapter::Directory(sink), hash, entries)
                }
            };
            let mut partials = self.partials.lock().await;
            if cancel.is_cancelled() || generation != self.generation.load(Ordering::Acquire) {
                return Err(if cancel.is_cancelled() {
                    self.tasks.stop_reason(&offer.id)
                } else {
                    FileError::ServiceDisabled
                });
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
            let sink = ReceiveSink {
                pending_manifest: None,
                publication: None,
                task: offer.id.clone(),
                journal: self.journal.clone(),
                adapter,
                active: None,
            };
            let partial = Arc::new(tokio::sync::Mutex::new(PartialFile::reopen(
                checkpoint, entries, sink, hash,
            )));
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
        let adapter = if offer.selected_destination {
            let destination = self
                .destinations
                .lock()
                .unwrap()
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
                .map(|target| target.destination.clone())
                .ok_or(FileError::Rejected)?;
            match destination {
                DropDestination::Local(dir) if external_backend.is_none() => {
                    self.prepare_local_sink(&dir, offer).await?
                }
                DropDestination::Local(_) => return Err(FileError::Rejected),
                #[cfg(any(windows, test))]
                DropDestination::Companion(storage) => {
                    ReceiveAdapter::External(storage.open_receive(offer).await?)
                }
            }
        } else if let Some(backend) = external_backend {
            let attachment_id = backend.attachment_id().ok_or(FileError::ServiceDisabled)?;
            let directory = backend
                .receive_directory()
                .map_err(|error| storage_error(error, FileError::SaveFailed))?
                .ok_or(FileError::ServiceDisabled)?;
            let sink = backend
                .accept_inbound_at(offer, peer, &directory)
                .await
                .map_err(|error| storage_error(error, FileError::SaveFailed))?;
            ReceiveAdapter::Companion {
                sink,
                directory,
                attachment_id,
                backend,
            }
        } else {
            let setting = self
                .directory
                .lock()
                .unwrap()
                .clone()
                .ok_or(FileError::ServiceDisabled)?;
            let dir = tokio::task::spawn_blocking(move || setting.resolve())
                .await
                .map_err(|_| FileError::SaveFailed)??;
            self.prepare_local_sink(&dir, offer).await?
        };
        let external = matches!(&adapter, ReceiveAdapter::External(_));
        let mut sink = ReceiveSink {
            pending_manifest: None,
            publication: None,
            task: offer.id.clone(),
            journal: self.journal.clone(),
            adapter,
            active: None,
        };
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
        let file = if external {
            PartialFile::new(offer.clone(), peer.into(), sink)
        } else {
            PartialFile::durable(offer.clone(), peer.into(), sink)
        };
        let partial = Arc::new(tokio::sync::Mutex::new(file));
        partials.insert(offer.id.clone(), partial.clone());
        Ok(partial)
    }

    async fn prepare_local_sink(
        &self,
        dir: &Path,
        offer: &FileOffer,
    ) -> Result<ReceiveAdapter, FileError> {
        Ok(if offer.tree_entries.is_some() {
            let directory = dir.to_owned();
            let name = offer.name.clone();
            let sink = tokio::task::spawn_blocking(move || TreeSink::new(&directory, &name))
                .await
                .map_err(|_| FileError::SaveFailed)??;
            ReceiveAdapter::Directory(sink.with_manifest(self.journal.tree(&offer.id)))
        } else {
            ReceiveAdapter::File(NativeSink::new(dir, offer).await?)
        })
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
            self.mark_companion_cleanup_pending(&offer.id);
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
        let scoped = if connection.is_member() {
            // FileChannels must see the paired identity before charging new work.
            None
        } else {
            match self.channels.admit_scoped() {
                Ok(permit) => Some(permit),
                Err(reason) => {
                    Self::abort_receiver(&connection, reason);
                    return;
                }
            }
        };
        let mut jobs = self.jobs.lock().unwrap();
        {
            let mut receivers = self.receivers.lock().unwrap();
            if self.stopped.load(Ordering::Acquire) {
                Self::abort_receiver(&connection, FileError::ServiceDisabled);
                return;
            }
            receivers.insert(connection.flow_id(), connection.clone());
        }
        let owner = ReceiveOwner {
            service: self.clone(),
            connection: connection.flow_id(),
        };
        jobs.retain(|job| !job.is_finished());
        jobs.push(tokio::spawn(async move {
            let _permit = scoped;
            let owner = owner;
            owner.service.receive_inner(connection).await;
        }));
    }

    async fn receive_inner(self: &Arc<Self>, connection: ServiceTransport) {
        let remote = connection.remote_id();
        if connection.is_member() {
            let Ok(Some(pair)) = connection.take_channel() else {
                return;
            };
            // A carrier replacement after process restart can only find the
            // old in-memory channel or report it absent. It never opens a
            // receive when the service is disabled.
            let peer = remote.to_string();
            self.channels
                .serve(
                    remote,
                    pair.carrier_origin(),
                    connection,
                    pair,
                    self.channel_budget.clone(),
                    |purpose, resume| self.authorize_file_request(&peer, purpose, resume),
                    async |purpose, flow, stream| match purpose {
                        Purpose::Transfer => {
                            self.receive_operation(peer.clone(), flow, stream, None)
                                .await
                        }
                        Purpose::CheckSender => {
                            file_transfer::answer_sender(stream, |task, grant| {
                                self.authorize_file_request(&peer, purpose, false).ok()?;
                                if grant.is_some() {
                                    return None;
                                }
                                self.tasks.retains_send(task, &peer, None)
                            })
                            .await
                        }
                    },
                )
                .await;
        } else if self.member_pair(&remote.to_string()) {
            connection.abort(
                file_transfer::stop_code(FileError::Rejected),
                b"member files require a paired channel",
            );
        } else if let Ok(mut stream) = connection.stream(false).await {
            let peer = remote.to_string();
            match file_transfer::accept_guest_files(&mut stream, self.local_invitation, |grant| {
                self.permits_guest_files(&peer, grant)
            })
            .await
            {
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

    fn authorize_file_request(
        &self,
        peer: &str,
        purpose: Purpose,
        resume: bool,
    ) -> Result<(), FileError> {
        match purpose {
            Purpose::Transfer if !self.enabled() && !resume => Err(FileError::ServiceDisabled),
            Purpose::Transfer if self.permits(peer, true) => Ok(()),
            Purpose::CheckSender if self.member_pair(peer) && self.permits(peer, false) => Ok(()),
            _ => Err(FileError::Rejected),
        }
    }

    async fn answer_receive_request<'a>(
        &self,
        request: &'a FileRequest,
        stream: &mut file_transfer::FileStream,
        peer: &str,
        guest_grant: Option<Hash>,
    ) -> Option<file_transfer::ReceiveOffer<'a>> {
        request
            .transfer_or_answer(
                stream,
                &self.tasks,
                peer,
                guest_grant,
                || {
                    if !self.enabled() {
                        Err(FileError::ServiceDisabled)
                    } else if self.retained_receive_access(peer, guest_grant) {
                        Ok(())
                    } else {
                        Err(FileError::Rejected)
                    }
                },
                |offer| async move {
                    let recovery = if self.external_backend().is_none() {
                        self.recover_native_receipt(offer, peer, guest_grant).await
                    } else {
                        self.recover_companion_receipt(offer, peer, guest_grant)
                            .await
                    };
                    if recovery.is_err() {
                        return file_transfer::ReceiveCleanup::Publishing;
                    }
                    self.journal.cleanup(offer, peer, guest_grant)
                },
            )
            .await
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
        let Some(request) = request
            .transfer_or_check_sender(&mut stream, |task, grant| {
                if grant != guest_grant
                    || !self.permits(&peer, false)
                    || !grant.is_some_and(|grant| self.permits_guest_files(&peer, grant))
                {
                    return None;
                }
                self.tasks.retains_send(task, &peer, guest_grant)
            })
            .await
        else {
            wait_for_sender(&connection).await;
            return;
        };
        // Never let reciprocal CheckSender probes wake each other.
        self.journal.retry_peer(&peer);
        let Some(request) = self
            .answer_receive_request(&request, &mut stream, &peer, guest_grant)
            .await
        else {
            wait_for_sender(&connection).await;
            return;
        };
        let offer = request.offer;
        if !offer.selected_destination
            && let Some(backend) = self.external_backend()
            && let Err(error) = backend.receive_directory()
        {
            let reason = storage_error(error, FileError::SaveFailed);
            let _ = stream.write_control(&Reply::Failed { reason }).await;
            let _ = stream.finish();
            wait_for_sender(&connection).await;
            return;
        }
        let needs_approval = peer.parse().ok().is_some_and(|peer| {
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
        let reservation = match request
            .begin_preparation(&self.tasks, &peer, needs_approval, &connection, |reason| {
                self.reject_receive(offer, &peer, reason)
            })
            .await
        {
            Ok(reservation) => reservation,
            Err(reply) => {
                let _ = stream.write_control(&reply).await;
                let _ = stream.finish();
                wait_for_sender(&connection).await;
                return;
            }
        };
        let partial = match self
            .prepare(offer, &peer, &reservation.token(), request.retained_only())
            .await
        {
            Ok(partial) => partial,
            Err(reason) => {
                if request.retained_only()
                    && self.external_backend().is_some()
                    && self.journal.receive(&offer.id).is_some()
                {
                    self.tasks.update(&offer.id, |task| {
                        task.state = file_transfer::FileState::Paused;
                        task.error = Some(reason);
                    });
                } else {
                    self.reject_receive(offer, &peer, reason).await;
                }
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
        partial.sink.active = Some((
            reservation.token(),
            connection.clone(),
            Arc::downgrade(self),
        ));
        let result = file_transfer::run_receive(
            &mut stream,
            &mut partial,
            &self.tasks,
            &connection,
            request.retained_only(),
        )
        .await;
        // Non-interruption stops do not call saved_during_close. Drain any
        // pending owner before releasing the reservation or allowing cleanup.
        let draining = partial.sink.publication.is_some();
        if draining {
            let _ = partial.sink.join_publication().await;
            if !partial.sink.publication_committed() {
                let reason = self.tasks.stop_reason(&id);
                file_transfer::discard_partial(&mut *partial, &self.tasks, reason).await;
            }
        }
        partial.sink.active = None;
        let managed = matches!(partial.sink.adapter, ReceiveAdapter::Companion { .. });
        if result.is_err()
            && let ReceiveAdapter::Companion {
                backend,
                attachment_id,
                ..
            } = &partial.sink.adapter
            && backend.attachment_id() != Some(*attachment_id)
            && let Some((checkpoint, journal::Location::Companion { .. })) =
                self.journal.receive(&id)
        {
            self.tasks.update(&id, |status| {
                status.state = file_transfer::FileState::Paused;
                status.error = None;
                status.bytes = checkpoint.offset;
            });
        }
        self.mark_companion_cleanup_pending(&id);
        if draining
            || (managed && partial.receipt.is_some())
            || result.is_err()
                && (managed
                    || partial.sink.publication_committed()
                    || !matches!(result, Err(FileError::Interrupted | FileError::Paused)))
        {
            // A published name must be reconciled via its journal, never
            // reopened for writes. Managed partials also outlive Conn #4.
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
    if error
        .downcast_ref::<io::Error>()
        .is_some_and(|cause| cause.kind() == io::ErrorKind::PermissionDenied)
    {
        FileError::Rejected
    } else {
        FileError::Interrupted
    }
}

#[cfg(test)]
mod guest_resume_tests {
    use super::*;
    use crate::{
        data_stream::DataStream,
        native_client::{ClientError, NativeClient},
        resources::{LanDiscovery, Resource, ResourceConfig, ResourceUse},
        service_policy::{GuestInvitation, Service, ServiceRule, now},
    };
    use serde_json::{Value, json};
    use std::{net::Ipv4Addr, process::Stdio};
    use tokio::{
        io::{AsyncBufReadExt, BufReader, Lines},
        process::{Child, ChildStdout, Command},
        time::{sleep, timeout},
    };

    type TestResult<T = ()> = Result<T, ClientError>;

    // Drive the existing Chromium host over its private controller pipe. Only
    // the UI commands differ; both receivers see identical guest wire traffic.
    struct Browser {
        child: Child,
        output: Lines<BufReader<ChildStdout>>,
    }

    impl Browser {
        async fn launch(profile: &Path) -> TestResult<Self> {
            let root = Path::new(env!("CARGO_MANIFEST_DIR"));
            let mut child = Command::new("node")
                .arg(root.join("browser-probe/harness/client-onboarding.mjs"))
                .arg(root.join("browser-probe/pkg"))
                .arg(std::env::var("PLAYWRIGHT_CHROMIUM_EXECUTABLE")?)
                .arg(profile)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .kill_on_drop(true)
                .spawn()?;
            let output = BufReader::new(child.stdout.take().unwrap()).lines();
            let mut browser = Self { child, output };
            assert_eq!(browser.message().await?["event"], "ready");
            browser.call("open", json!([])).await?;
            Ok(browser)
        }

        async fn message(&mut self) -> TestResult<Value> {
            let line = timeout(Duration::from_secs(30), self.output.next_line())
                .await??
                .ok_or("Chromium harness exited")?;
            Ok(serde_json::from_str(&line)?)
        }

        async fn call(&mut self, op: &str, args: Value) -> TestResult<Value> {
            let actor = if op == "close" { "runner" } else { "receiver" };
            let command = json!({"id":1, "actor":actor, "op":op, "args":args});
            let input = self.child.stdin.as_mut().unwrap();
            input.write_all(command.to_string().as_bytes()).await?;
            input.write_all(b"\n").await?;
            let reply = self.message().await?;
            assert_eq!(reply["ok"], true, "{op}: {}", reply["privateError"]);
            Ok(reply["result"].clone())
        }
    }

    enum Receiver {
        Native(NativeClient),
        Browser(Browser),
    }

    impl Receiver {
        async fn wait(&mut self, id: &str, state: &str, bytes: u64) -> TestResult {
            timeout(Duration::from_secs(15), async {
                loop {
                    let tasks = match self {
                        Self::Native(node) => json!(node.file_tasks()),
                        Self::Browser(browser) => {
                            browser.call("file_status", json!([])).await?["tasks"].clone()
                        }
                    };
                    if tasks
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|t| t["id"] == id && t["state"] == state && t["bytes"] == bytes)
                    {
                        return Ok(());
                    }
                    sleep(Duration::from_millis(20)).await;
                }
            })
            .await?
        }

        async fn decide(&mut self, action: &str, id: &str) -> TestResult {
            let changed = match self {
                Self::Native(node) => match action {
                    "approve_file" => node.approve_file(id)?,
                    "reject_file" => node.reject_file(id)?,
                    "cancel_file" => node.cancel_file(id)?,
                    _ => unreachable!(),
                },
                Self::Browser(browser) => browser.call(action, json!([id])).await? == true,
            };
            assert!(changed);
            Ok(())
        }
    }

    async fn request(
        guest: &NativeClient,
        invitation: &GuestInvitation,
        request: &impl Serialize,
    ) -> TestResult<(iroh::endpoint::Connection, DataStream)> {
        let connection = guest
            .runtime()
            .resources
            .connect(invitation.provider.clone(), file_transfer::FILE_ALPN)
            .await?;
        let mut stream = DataStream::open(&connection).await?;
        let grant = invitation.id();
        file_transfer::open_guest_files(
            &mut stream,
            Some(grant),
            FileScope::Original(Some(grant)),
            |id| id == grant,
        )
        .await?;
        stream.write_control(request).await?;
        Ok((connection, stream))
    }

    async fn exercise(
        receiver: &mut Receiver,
        guest: &NativeClient,
        invitation: &GuestInvitation,
    ) -> TestResult {
        for (index, action) in ["approve_file", "cancel_file", "reject_file"]
            .into_iter()
            .enumerate()
        {
            let offer = FileOffer {
                id: format!("{index:032x}"),
                name: format!("guest-{index}.txt"),
                size: 6,
                sha256: hex::encode(Sha256::digest(b"abcdef")),
                tree_entries: None,
                selected_destination: false,
            };
            let id = &offer.id;
            let resume = file_transfer::FileFollowUp::Resume {
                offer: offer.clone(),
            };
            let (first, mut stream) = request(guest, invitation, &offer).await?;
            receiver.wait(id, "awaiting_approval", 0).await?;
            receiver.decide("approve_file", id).await?;
            assert!(matches!(
                stream.read_control().await?,
                Reply::Ready { offset: 0 }
            ));
            stream.write_chunk(b"abc").await?;
            receiver.wait(id, "transferring", 3).await?;
            // The real receiver may check the sender's retention between manual
            // attempts. Keep the matching guest task in the sender's task table.
            guest.runtime().files.tasks.restore(
                &file_transfer::TaskRecord::<(), (), ()>::Send {
                    checkpoint: file_transfer::SendCheckpoint {
                        identity: file_transfer::TaskIdentity {
                            offer: offer.clone(),
                            peer: invitation.provider.id.to_string(),
                            attempts: 1,
                            guest_grant: Some(invitation.id()),
                        },
                        bytes: 3,
                        resumed: 0,
                        commit_possible: false,
                        restart_required: false,
                    },
                    source: (),
                },
                None,
                false,
            )?;
            first.close(0u32.into(), b"transfer interrupted");
            receiver.wait(id, "paused", 3).await?;

            let (retry, _stream) = request(guest, invitation, &resume).await?;
            receiver.wait(id, "awaiting_approval", 3).await?;
            retry.close(0u32.into(), b"approval interrupted");
            receiver.wait(id, "paused", 3).await?;

            let staging = match receiver {
                Receiver::Native(node) => {
                    let path = node
                        .file_tasks()
                        .into_iter()
                        .find(|t| t.id == *id)
                        .unwrap()
                        .local_path
                        .unwrap();
                    assert_eq!(std::fs::read(&path)?, b"abc");
                    Some(path)
                }
                Receiver::Browser(browser) => {
                    assert_eq!(browser.call("file_partial_size", json!([id])).await?, 3);
                    None
                }
            };
            let (retry, mut stream) = request(guest, invitation, &resume).await?;
            receiver.wait(id, "awaiting_approval", 3).await?;
            receiver.decide(action, id).await?;
            if action != "approve_file" {
                let (state, expected) = if action == "cancel_file" {
                    ("cancelled", FileError::Cancelled)
                } else {
                    ("failed", FileError::Rejected)
                };
                assert!(
                    matches!(stream.read_control().await?, Reply::Failed { reason } if reason == expected)
                );
                receiver.wait(id, state, 3).await?;
                match receiver {
                    Receiver::Native(_) => assert!(!staging.unwrap().try_exists()?),
                    Receiver::Browser(browser) => {
                        let names = browser.call("file_list", json!([])).await?;
                        let partial = format!(".partial-{id}");
                        assert!(
                            !names
                                .as_array()
                                .unwrap()
                                .iter()
                                .any(|name| name.as_str() == Some(partial.as_str()))
                        );
                    }
                }
                retry.close(0u32.into(), b"done");
                continue;
            }

            assert!(matches!(
                stream.read_control().await?,
                Reply::Ready { offset: 3 }
            ));
            stream.write_chunk(b"def").await?;
            stream.write_chunk(&[]).await?;
            stream.finish()?;
            let Reply::Saved { receipt } = stream.read_control().await? else {
                panic!("missing receipt for resumed file");
            };
            assert_eq!(receipt.sha256, offer.sha256);
            receiver.wait(id, "complete", 6).await?;
            // Let the receiver finish draining this stream and release its owner.
            timeout(Duration::from_secs(10), retry.closed()).await?;
            let (replay, mut stream) = request(guest, invitation, &resume).await?;
            assert!(
                matches!(stream.read_control().await?, Reply::Saved { receipt: saved } if saved == receipt)
            );
            replay.close(0u32.into(), b"done");
            match receiver {
                Receiver::Native(node) => {
                    let task = node.file_tasks().into_iter().find(|t| t.id == *id).unwrap();
                    assert_eq!(
                        std::fs::read(task.saved_receive_path().unwrap())?,
                        b"abcdef"
                    );
                }
                Receiver::Browser(browser) => {
                    let file = browser
                        .call("file_hash", json!([receipt.saved_name, false]))
                        .await?;
                    assert_eq!(file["size"], 6);
                    assert_eq!(file["sha256"], offer.sha256);
                }
            }
        }
        Ok(())
    }

    async fn run(browser: bool) -> TestResult {
        let root = tempfile::tempdir()?;
        let mut server = iroh_relay::server::ServerConfig::default();
        server.relay = Some(iroh_relay::server::RelayConfig::new((
            Ipv4Addr::LOCALHOST,
            0,
        )));
        let relay = iroh_relay::server::Server::spawn(server).await?;
        let url = relay.http_url().unwrap().to_string();
        let config = ResourceConfig {
            replacement: Some(vec![Resource {
                url: url.clone(),
                uses: [ResourceUse::DataRelay].into(),
                limitation: "loopback fixture".into(),
            }]),
            lan_discovery: LanDiscovery::Disabled,
            ..Default::default()
        };
        let rule = ServiceRule {
            guests: true,
            ..Default::default()
        };
        let expires = now() + 300;
        let (mut receiver, invitation) = if browser {
            let mut host = Browser::launch(&root.path().join("profiles")).await?;
            let config = json!({"relays":[url],"rtc_enabled":false}).to_string();
            let status = host.call("start", json!(["create", config])).await?;
            let peer = status["id"].as_str().unwrap();
            let address = EndpointAddr::new(peer.parse()?).with_relay_url(url.parse()?);
            host.call("export_paper_recovery_card", json!([true]))
                .await?;
            host.call("acknowledge_recovery_saved", json!([])).await?;
            host.call("enable_files", json!([])).await?;
            host.call(
                "set_service_rule",
                json!([peer, "files", null, serde_json::to_string(&rule)?]),
            )
            .await?;
            // WebAssembly i64 arguments accept decimal strings over the JSON pipe.
            let invite = host
                .call(
                    "issue_guest",
                    json!([serde_json::to_string(&address)?, expires.to_string()]),
                )
                .await?;
            (
                Receiver::Browser(host),
                GuestInvitation::decode(invite.as_str().unwrap().as_bytes())?,
            )
        } else {
            let node = NativeClient::create_with_resources(
                root.path().join("provider"),
                Ipv4Addr::LOCALHOST,
                config.clone(),
            )
            .await?;
            node.export_recovery_card(Some("test-passphrase")).await?;
            node.acknowledge_recovery_saved().await?;
            let directory = root.path().join("received");
            std::fs::create_dir(&directory)?;
            node.enable_files(&directory).await?;
            let previous = node.service_rule_status(Service::Files).await?.revision;
            node.set_service_rule(node.status().await.node.node_id, Service::Files, previous, rule)
                .await?;
            let invitation = node.issue_guest(node.address(), expires).await?;
            (Receiver::Native(node), invitation)
        };
        let guest = NativeClient::join_guest_with_resources(
            root.path().join("guest"),
            &invitation,
            Ipv4Addr::LOCALHOST,
            config,
        )
        .await?;
        guest.redeem_guest().await?;
        exercise(&mut receiver, &guest, &invitation).await?;
        guest.close().await?;
        match receiver {
            Receiver::Native(node) => node.close().await?,
            Receiver::Browser(mut host) => {
                host.call("close", json!([])).await?;
                assert!(host.child.wait().await?.success());
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn native_guest_resume_after_approval_disconnect() -> TestResult {
        run(false).await
    }

    #[tokio::test]
    #[ignore = "requires current browser-probe/pkg, Playwright and PLAYWRIGHT_CHROMIUM_EXECUTABLE"]
    async fn chromium_guest_resume_after_approval_disconnect() -> TestResult {
        run(true).await
    }
}

#[cfg(test)]
mod storage_tests {
    use super::*;

    #[cfg(windows)]
    #[tokio::test]
    async fn single_file_receive_can_identify_its_empty_windows_partial() {
        let directory = tempfile::tempdir().unwrap();
        let offer = checkpoint("00000000000000000000000000000000", "received.txt", b"")
            .identity
            .offer;
        let mut sink = NativeSink::new(directory.path(), &offer).await.unwrap();
        assert_eq!(
            file_identity(sink.file.as_ref().unwrap()).unwrap(),
            sink.identity
        );
        assert_eq!(
            sink.file.as_ref().unwrap().metadata().await.unwrap().len(),
            0
        );
        sink.abort().await.unwrap();
    }

    fn test_gate() -> crate::admission_gate::AdmissionGate {
        let local = iroh::SecretKey::from_bytes(&[7; 32]).public();
        crate::admission_gate::AdmissionGate::new(
            local,
            crate::admission_proof::AdmissionScope::new([1; 32], 1),
            None,
        )
    }

    fn checkpoint(id: &str, name: &str, content: &[u8]) -> ReceiveCheckpoint {
        let sha256 = hex::encode(Sha256::digest(content));
        ReceiveCheckpoint {
            identity: file_transfer::TaskIdentity {
                offer: FileOffer {
                    id: id.into(),
                    name: name.into(),
                    size: content.len() as u64,
                    sha256: sha256.clone(),
                    tree_entries: None,
                    selected_destination: false,
                },
                peer: p2panda_core::SigningKey::generate()
                    .verifying_key()
                    .to_string(),
                attempts: 1,
                guest_grant: None,
            },
            offset: content.len() as u64,
            prefix: sha256,
            next_entry: 1,
            current_offset: None,
        }
    }

    #[tokio::test]
    async fn staged_source_basename_survives_publication_and_receipt() {
        let profile = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let files = NativeFiles::open(
            test_gate(),
            ChannelContext::new(Default::default()).unwrap(),
            profile.path(),
            None,
        )
        .unwrap();
        let bytes = b"body";
        let staged = profile.path().join("picker-random.tmp");
        std::fs::write(&staged, bytes).unwrap();
        let long = format!("{}.txt", "a".repeat(240));
        let peer = p2panda_core::SigningKey::generate()
            .verifying_key()
            .to_string();
        for (name, expected) in [
            (".gitignore", ".gitignore"),
            ("gitignore", "gitignore"),
            (&long, long.as_str()),
            (".gitignore", ".gitignore (2)"),
        ] {
            let file = FileSelection::open(&staged).await.unwrap();
            let task = NativeFiles::send_task(&peer, name.to_owned(), file.size).unwrap();
            let mut source = PreparedSource::Local(owned_source(Outgoing::File(file.source)));
            let (offer, _) = files
                .prepare_offer(&task, &mut source, false)
                .await
                .unwrap();
            assert_eq!(offer.name, name);
            offer.validate().unwrap();

            let mut sink = NativeSink::new(dest.path(), &offer).await.unwrap();
            sink.write(0, bytes.to_vec()).await.unwrap();
            let saved = sink.save().await.unwrap();
            assert_eq!(saved, expected);
            assert_eq!(std::fs::read(dest.path().join(&saved)).unwrap(), bytes);
            let receipt = checkpoint(&task.id, name, bytes).receipt(saved);
            let Ok(verified) = SendError::receipt(&offer, receipt.clone()) else {
                panic!("expected receipt to pass validation");
            };
            assert_eq!(verified, receipt);
        }
        assert_eq!(std::fs::read_dir(dest.path()).unwrap().count(), 4);
        for invalid in [
            String::from("a/b"),
            "a".repeat(file_transfer::MAX_BASENAME + 1),
        ] {
            assert!(matches!(
                NativeFiles::send_task(&peer, invalid, bytes.len() as u64),
                Err(FileError::InvalidFile)
            ));
        }
    }

    #[tokio::test]
    async fn companion_tree_open_checks_selected_path_and_version() {
        let source = tempfile::tempdir().unwrap();
        for (dir, bytes) in [("a", b"alpha".as_slice()), ("b", b"beta".as_slice())] {
            std::fs::create_dir(source.path().join(dir)).unwrap();
            std::fs::write(source.path().join(dir).join("leaf"), bytes).unwrap();
        }
        let root = tree_fs::open_root(source.path(), false).unwrap();
        let tree = CompanionShareTree::scan(root, source.path()).unwrap();
        let manifest = tree.manifest_page(0, 4);
        assert_eq!(manifest[2].name, "leaf");
        assert_eq!(manifest[2].parent, manifest[0].id);
        let id = manifest[2].id;
        let relative = Path::new("a").join("leaf");
        assert!(matches!(
            tree.open(id, &Path::new("b").join("leaf"), 0).await,
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied
        ));
        let (size, mut body) = tree.open(id, &relative, 2).await.unwrap();
        let mut bytes = Vec::new();
        body.read_to_end(&mut bytes).await.unwrap();
        assert_eq!((size, bytes.as_slice()), (5, b"pha".as_slice()));
        std::fs::write(source.path().join(&relative), b"changed").unwrap();
        assert!(tree.open(id, &relative, 0).await.is_err());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn restoring_a_local_receiver_requires_a_writable_pinned_folder() {
        let profile = tempfile::tempdir().unwrap();
        let root = profile.path().canonicalize().unwrap();
        let saved = root.join("received");
        let files = NativeFiles::open(
            test_gate(),
            ChannelContext::new(Default::default()).unwrap(),
            &root,
            None,
        )
        .unwrap();
        files.restore_linux_receiver(saved.clone()).await.unwrap();
        assert!(!saved.exists());
        assert_eq!(files.receive_directory().unwrap(), None);

        std::fs::write(&saved, b"keep").unwrap();
        files.restore_linux_receiver(saved.clone()).await.unwrap();
        assert_eq!(std::fs::read(&saved).unwrap(), b"keep");
        assert_eq!(files.receive_directory().unwrap(), None);
        std::fs::remove_file(&saved).unwrap();

        let redirected = root.join("other");
        std::fs::create_dir(&redirected).unwrap();
        std::os::unix::fs::symlink(&redirected, &saved).unwrap();
        files.restore_linux_receiver(saved.clone()).await.unwrap();
        assert_eq!(std::fs::read_dir(redirected).unwrap().count(), 0);
        assert_eq!(files.receive_directory().unwrap(), None);
        std::fs::remove_file(&saved).unwrap();

        std::fs::create_dir(&saved).unwrap();
        files.restore_linux_receiver(saved.clone()).await.unwrap();
        assert_eq!(std::fs::read_dir(&saved).unwrap().count(), 0);
        assert_eq!(files.receive_directory().unwrap(), Some(saved));
    }

    #[tokio::test]
    async fn receipt_write_failure_preserves_the_original_intent_until_reconciliation() {
        let profile = tempfile::tempdir().unwrap();
        let user = tempfile::tempdir().unwrap();
        let id = NativeFiles::new_task_id();
        let checkpoint = checkpoint(&id, "once.txt", b"body");
        let task = &checkpoint.identity;
        let mut sink = ReceiveSink {
            pending_manifest: None,
            publication: None,
            task: id.clone(),
            journal: journal::Journal::open(profile.path()).unwrap(),
            adapter: ReceiveAdapter::File(NativeSink::new(user.path(), &task.offer).await.unwrap()),
            active: None,
        };
        sink.write(0, b"body".to_vec()).await.unwrap();
        sink.persist(&checkpoint).await.unwrap();
        let name = sink.save_checkpoint(&checkpoint).await.unwrap();
        let receipt = checkpoint.receipt(name);
        let path = profile.path().join("file-tasks-v1");
        let offline = profile.path().join("offline");
        std::fs::rename(&path, &offline).unwrap();
        assert_eq!(
            sink.persist_receipt(&checkpoint, &receipt).await,
            Err(FileError::SaveFailed)
        );
        assert!(matches!(
            sink.journal.cleanup(&task.offer, &task.peer, None),
            file_transfer::ReceiveCleanup::Publishing
        ));
        drop(sink);
        std::fs::rename(offline, path).unwrap();
        for _ in 0..2 {
            let journal = journal::Journal::open(profile.path()).unwrap();
            assert!(matches!(
                journal.cleanup(&task.offer, &task.peer, None),
                file_transfer::ReceiveCleanup::Saved { identity, receipt: saved }
                    if &identity == task && saved == receipt
            ));
        }
        assert_eq!(std::fs::read_dir(user.path()).unwrap().count(), 1);
        assert_eq!(
            std::fs::read(user.path().join("once.txt")).unwrap(),
            b"body"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn published_file_and_tree_survive_sync_failure_without_a_second_name() {
        use crate::native_files::faults::Fault;
        for tree in [false, true] {
            let profile = tempfile::tempdir().unwrap();
            let user = tempfile::tempdir().unwrap();
            let id = "00000000000000000000000000000001";
            let mut checkpoint = checkpoint(id, "saved", if tree { b"" } else { b"body" });
            let journal = journal::Journal::open(profile.path()).unwrap();
            let adapter = if tree {
                checkpoint.identity.offer.tree_entries = Some(0);
                ReceiveAdapter::Directory(TreeSink::new(user.path(), "saved").unwrap())
            } else {
                let mut file = NativeSink::new(user.path(), &checkpoint.identity.offer)
                    .await
                    .unwrap();
                file.write(0, b"body".to_vec()).await.unwrap();
                ReceiveAdapter::File(file)
            };
            let mut sink = ReceiveSink {
                pending_manifest: None,
                publication: None,
                task: id.into(),
                journal,
                adapter,
                active: None,
            };
            sink.persist(&checkpoint).await.unwrap();
            let fault = Fault::DirectorySync.inject(user.path());
            assert_eq!(
                sink.save_checkpoint(&checkpoint).await,
                Err(FileError::SaveFailed)
            );
            assert!(sink.publication_committed());
            assert!(sink.local_path().is_none());
            assert_eq!(sink.discard().await, Err(FileError::SaveFailed));
            assert!(sink.journal.clear_partial(id).is_err());
            assert!(sink.journal.publishing(id).is_some());
            drop(sink);
            let open = || {
                NativeFiles::open(
                    test_gate(),
                    ChannelContext::new(Default::default()).unwrap(),
                    profile.path(),
                    None,
                )
                .unwrap()
            };
            let files = open();
            let task = &checkpoint.identity;
            let recover = || files.recover_native_receipt(&task.offer, &task.peer, None);
            assert_eq!(recover().await, Err(FileError::SaveFailed));
            assert!(files.tasks.status_for(id).unwrap().receipt.is_none());
            let saved = user.path().join("saved");
            if tree {
                assert!(saved.is_dir());
            } else {
                assert_eq!(std::fs::read(&saved).unwrap(), b"body");
            }
            drop(fault);
            let displaced = user.path().join("moved");
            std::fs::rename(&saved, &displaced).unwrap();
            std::fs::write(&saved, b"else").unwrap();
            assert_eq!(recover().await, Err(FileError::SaveFailed));
            assert_eq!(std::fs::read(&saved).unwrap(), b"else");
            assert!(open().journal.publishing(id).is_some());
            std::fs::remove_file(&saved).unwrap();
            std::fs::rename(displaced, &saved).unwrap();
            recover().await.unwrap();
            assert_eq!(
                files.tasks.status_for(id).unwrap().receipt,
                Some(checkpoint.receipt("saved".into()))
            );
            assert_eq!(
                open().tasks.status_for(id).unwrap().local_path.as_deref(),
                Some(saved.as_path())
            );
            assert_eq!(std::fs::read_dir(user.path()).unwrap().count(), 1);
        }
    }

    #[tokio::test]
    async fn restart_verdict_releases_the_sealed_reader_and_survives_reopen() {
        use crate::spool_file::{SpoolBudget, UploadSpool};
        static BUDGET: SpoolBudget = SpoolBudget::new(4, 4);
        let profile = tempfile::tempdir().unwrap();
        let open = || {
            NativeFiles::open(
                test_gate(),
                ChannelContext::new(Default::default()).unwrap(),
                profile.path(),
                None,
            )
            .unwrap()
        };
        let files = open();
        let id = NativeFiles::new_task_id();
        let identity = checkpoint(&id, "test.bin", b"body").identity;
        let offer = identity.offer;
        let mut upload = UploadSpool::create(profile.path(), &BUDGET).unwrap();
        upload.append(b"body").unwrap();
        let reader = upload
            .seal(offer.size, &offer.sha256)
            .unwrap()
            .into_reader();
        let mut status = FileTaskStatus::new(
            id.clone(),
            "send",
            identity.peer.clone(),
            offer.name.clone(),
            offer.size,
        );
        status.attempts = 1;
        let (_, first) = files.tasks.begin_send_attempt(status).unwrap();
        let retained = RetainedSend {
            original: journal::Source {
                address: EndpointAddr::new(identity.peer.parse().unwrap()),
                path: None,
                blake3: None,
            },
            offer,
            source: Some(PreparedSource::Local(Outgoing::File(Box::new(
                SealedReader(Arc::new(Mutex::new(reader))),
            )))),
            commit_possible: false,
        };
        let result = files
            .settle_send(retained, true, Err(FileError::Paused))
            .await;
        files.tasks.finish(&id, &result);
        assert!(BUDGET.reserve_file(1).is_err());
        let (_, second) = files.tasks.begin_resume_attempt(&id).unwrap();
        assert!(!files.tasks.cancel_attempt(&first));
        files.tasks.update(&id, |status| {
            status.error = Some(FileError::RestartRequired)
        });
        let retained = files.paused_sends.lock().unwrap().remove(&id).unwrap();
        let result = files
            .settle_send(retained, true, Err(FileError::Paused))
            .await;
        files.tasks.finish(&id, &result);
        assert!(BUDGET.reserve_file(4).is_ok());
        assert_eq!(files.tasks.attempt_status(&first).unwrap().error, None);
        assert_eq!(
            files.tasks.attempt_status(&second).unwrap().error,
            Some(FileError::RestartRequired)
        );
        drop(files);
        let files = open();
        assert!(!files.paused_sends.lock().unwrap().contains_key(&id));
        assert_eq!(
            files.tasks.retains_send(&id, &identity.peer, None),
            Some(true)
        );
        assert_eq!(
            files.tasks.status_for(&id).unwrap().error,
            Some(FileError::RestartRequired)
        );
        files.abandon(&id).unwrap();
        assert_eq!(
            open().tasks.retains_send(&id, &identity.peer, None),
            Some(false)
        );
    }

    #[tokio::test]
    async fn staged_reselection_uses_the_companion_proof_after_reopen() {
        let profile = tempfile::tempdir().unwrap();
        let id = NativeFiles::new_task_id();
        let identity = checkpoint(&id, "source", b"body").identity;
        let candidate = profile.path().join("candidate");
        std::fs::write(&candidate, b"body").unwrap();
        let mut original = FileSelection::open(candidate.clone()).await.unwrap().source;
        let (sha, blake) = companion_file_digests(&mut original, 4).await.unwrap();
        assert_eq!(sha, identity.offer.sha256);
        journal::Journal::open(profile.path())
            .unwrap()
            .write(journal::Record::Send {
                source: journal::Source {
                    address: EndpointAddr::new(identity.peer.parse().unwrap()),
                    path: None,
                    blake3: Some(blake),
                },
                checkpoint: file_transfer::SendCheckpoint {
                    identity,
                    bytes: 2,
                    resumed: 0,
                    commit_possible: false,
                    restart_required: false,
                },
            })
            .unwrap();
        let files = NativeFiles::open(
            test_gate(),
            ChannelContext::new(Default::default()).unwrap(),
            profile.path(),
            None,
        )
        .unwrap();
        let task = files.tasks.status_for(&id).unwrap();
        let mut retained = files.paused_sends.lock().unwrap().remove(&id).unwrap();
        for bytes in [b"Body", b"body"] {
            std::fs::write(&candidate, bytes).unwrap();
            let recovery = SendRecovery::Staged {
                size: 4,
                source: Box::new(FileSelection::open(candidate.clone()).await.unwrap().source),
            };
            let result = files.recover_source(&task, &mut retained, recovery).await;
            if bytes == b"Body" {
                assert_eq!(result, Err(FileError::IntegrityMismatch));
                assert!(retained.source.is_none());
            } else {
                result.unwrap();
                assert!(retained.source.is_some());
            }
            assert_eq!(retained.original.blake3, Some(blake));
        }
    }

    #[test]
    fn abandon_removes_an_unconfirmed_sender_checkpoint_across_reopen() {
        let profile = tempfile::tempdir().unwrap();
        let id = "00000000000000000000000000000001";
        let original = checkpoint(id, "sent.txt", b"saved");
        let address = EndpointAddr::new(original.identity.peer.parse().unwrap());
        journal::Journal::open(profile.path())
            .unwrap()
            .write(journal::Record::Send {
                checkpoint: file_transfer::SendCheckpoint {
                    identity: original.identity,
                    bytes: 5,
                    resumed: 2,
                    commit_possible: true,
                    restart_required: false,
                },
                source: journal::Source {
                    address,
                    path: None,
                    blake3: None,
                },
            })
            .unwrap();
        let open = || {
            NativeFiles::open(
                test_gate(),
                ChannelContext::new(Default::default()).unwrap(),
                profile.path(),
                None,
            )
            .unwrap()
        };
        let files = open();
        let restored = files.tasks.status_for(id).unwrap();
        assert_eq!(restored.state, file_transfer::FileState::ResultUnconfirmed);
        assert!(restored.can_check_saved);
        assert_eq!((restored.bytes, restored.resumed_bytes), (5, 2));
        assert_eq!(files.check_send(&restored.peer), Err(FileError::Rejected));

        files.abandon(id).unwrap();
        assert!(files.tasks.status_for(id).is_none());
        assert!(!files.paused_sends.lock().unwrap().contains_key(id));
        drop(files);
        assert!(open().tasks.status_for(id).is_none());
    }

    #[tokio::test]
    async fn companion_profile_open_does_not_recover_native_publication_or_delete_native_staging() {
        let profile = tempfile::tempdir().unwrap();
        let user = tempfile::tempdir().unwrap();
        let journal = journal::Journal::open(profile.path()).unwrap();
        let publish_id = "00000000000000000000000000000001";
        let cleanup_id = "00000000000000000000000000000002";
        let pending = user.path().join(format!(".miocube-{publish_id}.partial"));
        let discard = user.path().join(format!(".miocube-{cleanup_id}.partial"));
        let saved = user.path().join("published.txt");
        std::fs::write(&pending, b"saved").unwrap();
        std::fs::write(&discard, b"discard").unwrap();
        std::fs::hard_link(&pending, &saved).unwrap();
        let location = |path: &Path| journal::Location::File {
            path: journal::StoredPath(path.to_owned()),
            identity: file_identity(&std::fs::File::open(path).unwrap()).unwrap(),
        };
        let publishing = checkpoint(publish_id, "published.txt", b"saved");
        journal
            .before_publish(&publishing, location(&pending), &saved)
            .unwrap();
        let clearing = checkpoint(cleanup_id, "discarded.txt", b"discard");
        journal
            .write(journal::Record::Cleared {
                identity: clearing.identity.clone(),
                staging: Some((clearing, location(&discard))),
            })
            .unwrap();
        drop(journal);

        let hub = Arc::new(crate::windows_service::collab_files::ServiceFileDataHub::new());
        let files = NativeFiles::open_with_backend(
            test_gate(),
            ChannelContext::new(Default::default()).unwrap(),
            profile.path(),
            None,
            Some(hub.into_native_file_transfer_backend()),
        )
        .unwrap();
        assert_eq!(
            files.tasks.status_for(publish_id).unwrap().state,
            file_transfer::FileState::Paused
        );
        assert!(
            files
                .tasks
                .status_for(publish_id)
                .unwrap()
                .receipt
                .is_none()
        );
        assert_eq!(std::fs::read(&pending).unwrap(), b"saved");
        assert_eq!(std::fs::read(&saved).unwrap(), b"saved");
        assert_eq!(std::fs::read(&discard).unwrap(), b"discard");
        assert_eq!(files.journal.legacy_intents().len(), 2);
    }

    #[tokio::test]
    async fn cleared_receives_back_off_until_peer_contact_and_survive_reopen() {
        let profile = tempfile::tempdir().unwrap();
        let id = "00000000000000000000000000000001";
        let identity = checkpoint(id, "saved.txt", b"saved").identity;
        let open = || journal::Journal::open(profile.path()).unwrap();
        let journal = open();
        journal
            .commit(journal::Record::Cleared {
                identity: identity.clone(),
                staging: None,
            })
            .await
            .unwrap();
        assert!(journal.restorable().is_empty());
        assert_eq!(journal.cleared_tasks().len(), 1);
        assert!(journal.cleared_tasks().is_empty());
        journal.retry_peer("another peer");
        assert!(journal.cleared_tasks().is_empty());
        journal.retry_peer(&identity.peer);
        assert_eq!(journal.cleared_tasks().len(), 1);
        drop(journal);
        let journal = open();
        assert_eq!(journal.cleared_tasks().len(), 1);
        journal
            .ordered(move |journal| journal.forget_cleared(id))
            .await
            .unwrap();
        assert!(open().cleared_tasks().is_empty());
    }

    #[tokio::test]
    async fn companion_journal_restores_receipt_and_keeps_unacknowledged_cleanup_eligible() {
        let profile = tempfile::tempdir().unwrap();
        let user = tempfile::tempdir().unwrap();
        let hub = Arc::new(crate::windows_service::collab_files::ServiceFileDataHub::new());
        let open = || {
            Arc::new(
                NativeFiles::open_with_backend(
                    test_gate(),
                    ChannelContext::new(Default::default()).unwrap(),
                    profile.path(),
                    None,
                    Some(hub.into_native_file_transfer_backend()),
                )
                .unwrap(),
            )
        };

        let finished = checkpoint("00000000000000000000000000000001", "saved.txt", b"saved");
        let partial = checkpoint("00000000000000000000000000000002", "partial.txt", b"body");
        let pending = partial.identity.offer.id.clone();
        let receipt = finished.receipt("saved.txt".to_owned());
        let journal = journal::Journal::open(profile.path()).unwrap();
        journal
            .write(journal::Record::Saved {
                identity: finished.identity,
                receipt: receipt.clone(),
                location: journal::StoredPath(user.path().join("saved.txt")),
            })
            .unwrap();
        journal
            .write(journal::Record::Receive {
                checkpoint: partial,
                location: journal::Location::Companion {
                    directory: journal::StoredPath(user.path().to_owned()),
                },
            })
            .unwrap();
        drop(journal);

        let files = open();
        assert_eq!(
            files.clear_receive(&pending, None).await,
            Err(FileError::ServiceDisabled)
        );
        assert!(files.journal.companion_cleanup_pending(&pending));
        drop(files);
        let reopened = open();
        let restored = reopened.tasks.status_for(&receipt.id).unwrap();
        assert_eq!(restored.receipt, Some(receipt));
        assert_eq!(
            reopened.tasks.status_for(&pending).unwrap().state,
            file_transfer::FileState::Paused
        );
        assert_eq!(
            reopened.clear_receive(&pending, None).await,
            Err(FileError::ServiceDisabled)
        );
        assert!(reopened.journal.companion_cleanup_pending(&pending));
    }

    #[tokio::test]
    async fn revoked_peer_cannot_read_receipt_recovered_by_pending_companion_lookup()
    -> Result<(), crate::native_client::ClientError> {
        use crate::{
            native_network::NativeNetwork,
            native_services::{NativeServices, PolicyCommits},
            service_policy::{Service, ServiceAction, ServiceRule},
        };

        // Pause only the companion's answer. Recovery, authorization and the
        // reply below use the same journal and receiver path as a peer request.
        struct Publication {
            directory: PathBuf,
            release: CancellationToken,
        }
        impl ExternalFileTransferBackend for Publication {
            fn attachment_id(&self) -> Option<u64> {
                Some(1)
            }
            fn receive_directory(&self) -> io::Result<Option<PathBuf>> {
                Ok(Some(self.directory.clone()))
            }
            fn set_receive_directory(
                &self,
                directory: Option<PathBuf>,
            ) -> FileBackendCall<'_, PathBuf> {
                Box::pin(async move { Ok(directory.unwrap()) })
            }
            fn lookup_published<'a>(
                &'a self,
                offer: &'a FileOffer,
                directory: &'a Path,
            ) -> FileBackendCall<'a, Option<PathBuf>> {
                Box::pin(async move {
                    self.release.cancelled().await;
                    let path = directory.join(&offer.name);
                    Ok(path.try_exists()?.then_some(path))
                })
            }
            fn accept_inbound<'a>(
                &'a self,
                _: &'a FileOffer,
                _: &'a str,
            ) -> FileBackendCall<'a, ReceiveBody> {
                unreachable!("result lookup must not open a sink")
            }
            fn cleanup_partial<'a>(&'a self, _: &'a str) -> FileBackendCall<'a, ()> {
                unreachable!("result lookup must not discard a partial")
            }
            fn open_approved_send_stream<'a>(
                &'a self,
                _: &'a str,
                _: u32,
                _: Option<u64>,
                _: &'a Path,
                _: u64,
            ) -> FileBackendCall<'a, (u64, SendBody)> {
                unreachable!("result lookup must not open a source")
            }
        }

        let root = tempfile::tempdir()?;
        let node = NativeNetwork::create(root.path().join("node")).await?;
        let member = node.node_key.verifying_key();
        let peer = member.to_string();
        let mut checkpoint = checkpoint("00000000000000000000000000000001", "saved.txt", b"saved");
        checkpoint.identity.peer.clone_from(&peer);
        let offer = checkpoint.identity.offer.clone();
        let receipt = checkpoint.receipt(offer.name.clone());
        let directory = root.path().join("received");
        std::fs::create_dir(&directory)?;
        std::fs::write(directory.join(&offer.name), b"saved")?;
        journal::Journal::open(&node.directory)?.write(journal::Record::Receive {
            checkpoint,
            location: journal::Location::Companion {
                directory: journal::StoredPath(directory.clone()),
            },
        })?;
        let release = CancellationToken::new();
        let files = Arc::new(NativeFiles::open_with_backend(
            node.admission_gate().clone(),
            ChannelContext::new(Default::default())?,
            &node.directory,
            None,
            Some(Arc::new(Publication {
                directory: directory.clone(),
                release: release.clone(),
            })),
        )?);
        files.enable(ReceiveDirectory::Fixed(directory)).await?;
        let services = Arc::new(tokio::sync::Mutex::new(NativeServices::load(&node).await?));
        let node = Arc::new(tokio::sync::Mutex::new(node));
        let policy = PolicyCommits::new(&node, &services, &files);
        policy.refresh_external_file_receiver().await?;
        assert!(files.enabled());
        let rule = |allowed, previous| {
            let mut rule = ServiceRule::default();
            rule.set_peer_allowed(member, allowed);
            ServiceAction::SetRule {
                provider: member,
                service: Service::Files,
                previous,
                rule,
            }
        };
        let revision = policy.apply(rule(true, None)).await?;

        let request = FileRequest::FollowUp(file_transfer::FileFollowUp::CheckResult { offer });
        let (stream, mut reply, _) = crate::data_stream::DataStream::local(4096);
        let mut stream = file_transfer::FileStream::from_data(stream);
        let mut answer = Box::pin(files.answer_receive_request(&request, &mut stream, &peer, None));
        assert!(futures_util::poll!(answer.as_mut()).is_pending());
        let revoked = policy.apply(rule(false, Some(revision))).await?;
        assert!(files.enabled());
        release.cancel();
        assert!(answer.await.is_none());
        let mut bytes = vec![0; reply.read_u32().await? as usize];
        reply.read_exact(&mut bytes).await?;
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&bytes)?,
            serde_json::json!({"type": "unknown"})
        );
        assert_eq!(
            files.tasks.status_for(&receipt.id).unwrap().receipt,
            Some(receipt.clone())
        );

        // Failed preparations churn only the in-memory task history. The
        // same authorized query must still see the journal after eviction.
        policy.apply(rule(true, Some(revoked))).await?;
        for index in 1..=file_transfer::TASK_HISTORY {
            let task = NativeFiles::send_task(&peer, "failed".into(), 1)?;
            files.tasks.begin(task.clone())?;
            files.tasks.finish(&task.id, &Err(FileError::SourceFailed));
            if index >= file_transfer::TASK_HISTORY - 1 {
                assert_eq!(
                    files.tasks.status_for(&receipt.id).is_some(),
                    index < file_transfer::TASK_HISTORY
                );
                let (stream, mut reply, _) = crate::data_stream::DataStream::local(4096);
                let mut stream = file_transfer::FileStream::from_data(stream);
                assert!(
                    files
                        .answer_receive_request(&request, &mut stream, &peer, None)
                        .await
                        .is_none()
                );
                let mut bytes = vec![0; reply.read_u32().await? as usize];
                reply.read_exact(&mut bytes).await?;
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(&bytes)?,
                    serde_json::json!({"type": "saved", "receipt": receipt})
                );
            }
        }
        drop(policy);
        Arc::into_inner(node).unwrap().into_inner().close().await;
        Ok(())
    }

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
            assert_eq!(
                sink.resume(offer.size, &prefix).await,
                Err(FileError::UnknownTask)
            );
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
    fn bounded_collision_scan_rechecks_new_gaps_and_keeps_extensions() {
        let root = tempfile::tempdir().unwrap();
        for name in file_transfer::saved_names("demo.pdf", 255, NATIVE_NAME_UNITS).take(100) {
            std::fs::write(root.path().join(name), []).unwrap();
        }
        let next = || {
            publication_names("demo.pdf", 255, NATIVE_NAME_UNITS, || {
                tree_fs::open_root(root.path(), false)
            })
            .nth(16)
            .unwrap()
        };
        assert_eq!(next(), "demo (101).pdf");
        std::fs::remove_file(root.path().join("demo (51).pdf")).unwrap();
        assert_eq!(next(), "demo (51).pdf");
    }

    #[test]
    fn native_components_apply_device_name_rules_only_on_windows() {
        for name in ["COM0.txt", "COM1.txt", "LPT¹.txt", "尾随 ", "尾随."] {
            assert_eq!(tree_fs::component(name).is_ok(), !cfg!(windows), "{name}");
        }
        assert!(tree_fs::component("普通文件.txt").is_ok());
        assert!(tree_fs::component("非法/路径").is_err());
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
        use crate::native_services::{NativeServices, PolicyCommits};
        use crate::service_policy::{Service, ServiceAction};

        let dir = tempfile::tempdir().unwrap();
        let node = NativeNetwork::create(dir.path().join("node"))
            .await
            .unwrap();
        let services = NativeServices::load(&node).await.unwrap();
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

        let provider = node.node_key.verifying_key();
        let node = Arc::new(tokio::sync::Mutex::new(node));
        let services = Arc::new(tokio::sync::Mutex::new(services));
        let policy = PolicyCommits::new(&node, &services, &files);
        policy
            .apply(ServiceAction::Declare {
                provider,
                service: Service::Files,
                previous: None,
                capable: true,
                enabled: true,
            })
            .await
            .unwrap();
        files.update_access(stale);

        let guard = files.access.lock().unwrap();
        let current = guard.as_ref().expect("access installed");
        assert_eq!(
            current.ledger.records().len(),
            1,
            "stale snapshot must never overwrite newer revocation/policy state"
        );
        drop(guard);
        drop(policy);
        Arc::into_inner(node).unwrap().into_inner().close().await;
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

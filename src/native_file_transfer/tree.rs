use super::{tree_fs as fs, *};
use crate::file_transfer::{
    BodyMode, FILE_BODY_CHUNK_BYTES, FileStream, TreeEntry, TreeKind, UploadObserver,
    UploadProgress,
};
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    fs::File as StdFile,
    io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

pub(super) enum Outgoing<S> {
    File(S),
    Directory(TreeSource),
}

pub(super) struct Root {
    pub task_id: String,
    pub name: String,
    pub size: u64,
    pub source: Result<Outgoing<NativeSource>, String>,
    pub path: PathBuf,
}
impl Root {
    pub fn select(path: PathBuf) -> io::Result<Self> {
        let never = AtomicBool::new(false);
        Self::select_cancellable(path, &never)
    }

    pub fn select_cancellable(path: PathBuf, cancelled: &AtomicBool) -> io::Result<Self> {
        if cancelled.load(Ordering::Relaxed) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "file selection cancelled",
            ));
        }
        let path = std::path::absolute(path)?;
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| io::Error::other("missing filename"))?
            .to_owned();
        let selected = Self::open_cancellable(&path, &name, cancelled);
        let (size, source) = match selected {
            Ok((size, source)) => (size, Ok(source)),
            Err(e) if cancelled.load(Ordering::Relaxed) => return Err(e),
            Err(e) => (0, Err(format!("{}: {e}", path.display()))),
        };
        Ok(Self {
            task_id: NativeFiles::new_task_id(),
            name,
            size,
            source,
            path,
        })
    }
    fn open_cancellable(
        path: &Path,
        name: &str,
        cancelled: &AtomicBool,
    ) -> io::Result<(u64, Outgoing<NativeSource>)> {
        if cancelled.load(Ordering::Relaxed) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "file selection cancelled",
            ));
        }
        fs::component(name)?;
        let file = fs::open_root(path, false)?;
        let meta = file.metadata()?;
        if meta.is_dir() {
            let tree = TreeSource::scan_cancellable(file, path, cancelled)?;
            Ok((tree.size, Outgoing::Directory(tree)))
        } else {
            Ok((
                meta.len(),
                Outgoing::File(NativeSource::new(File::from_std(file), meta.len())),
            ))
        }
    }
}

pub(super) struct TreeSource {
    entries: Vec<(TreeEntry, Option<NativeSource>)>,
    size: u64,
}
impl TreeSource {
    fn scan_cancellable(
        root: StdFile,
        display: &Path,
        cancelled: &AtomicBool,
    ) -> io::Result<Self> {
        let mut tree = Self {
            entries: Vec::new(),
            size: 0,
        };
        let mut dirs = VecDeque::from([(0, root, display.to_owned())]);
        while let Some((parent, dir, path)) = dirs.pop_front() {
            if cancelled.load(Ordering::Relaxed) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "file selection cancelled",
                ));
            }
            for name in fs::names(&dir)? {
                if cancelled.load(Ordering::Relaxed) {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "file selection cancelled",
                    ));
                }
                let display = path.join(&name);
                let file = fs::open_child(&dir, &name)
                    .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", display.display())))?;
                let meta = file.metadata()?;
                fs::check_object(&meta)
                    .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", display.display())))?;
                let id = tree.entries.len() as u64 + 1;
                let (kind, source) = if meta.is_dir() {
                    dirs.push_back((id, file, display));
                    (TreeKind::Directory, None)
                } else {
                    let size = meta.len();
                    tree.size = tree
                        .size
                        .checked_add(size)
                        .ok_or_else(|| io::Error::other("directory size overflow"))?;
                    (
                        TreeKind::File {
                            size,
                            sha256: String::new(),
                        },
                        Some(NativeSource::new(File::from_std(file), size)),
                    )
                };
                tree.entries.push((
                    TreeEntry {
                        id,
                        parent,
                        name,
                        kind,
                    },
                    source,
                ));
            }
        }
        Ok(tree)
    }
    pub fn count(&self) -> u64 {
        self.entries.len() as u64
    }
    #[cfg(any(windows, test))]
    pub fn drag_preview(&self) -> Option<Vec<DragEntry>> {
        // The richer preview is optional for Explorer's direct Files path.
        // Bound its work without reading file contents, even for large trees.
        if self.entries.len() > 4096 {
            return None;
        }
        Some(
            self.entries
                .iter()
                .map(|(entry, _)| DragEntry {
                    parent: entry.parent as usize,
                    name: entry.name.clone(),
                    size: match entry.kind {
                        TreeKind::Directory => None,
                        TreeKind::File { size, .. } => Some(size),
                    },
                })
                .collect(),
        )
    }

    pub async fn prepare(&mut self) -> Result<String, FileError> {
        let mut digest = Sha256::new();
        for (entry, source) in &mut self.entries {
            if let (TreeKind::File { size, sha256 }, Some(source)) = (&mut entry.kind, source) {
                *sha256 = file_transfer::source_digest(source, *size).await?;
            }
            file_transfer::update_tree_digest(&mut digest, entry);
        }
        Ok(hex::encode(digest.finalize()))
    }
    pub async fn send(
        &mut self,
        mut stream: FileStream,
        offer: &FileOffer,
        progress: &mut impl UploadObserver,
    ) -> Result<FileReceipt, file_transfer::SendError> {
        use file_transfer::SendError;
        let (next, mut offset, mut bytes) =
            match stream.read_control().await.map_err(SendError::wire)? {
                Reply::TreeReady {
                    next,
                    offset,
                    received,
                } if next >= 1 && next <= self.count() + 1 && received <= self.size => {
                    (next, offset, received)
                }
                Reply::Saved { receipt } => return SendError::receipt(offer, receipt),
                Reply::Failed { reason } => return Err(SendError::reply(reason)),
                _ => return Err(SendError::Unconfirmed(FileError::InvalidFile)),
            };
        let prefix: u64 = self.entries[..(next - 1) as usize]
            .iter()
            .filter_map(|(_, file)| file.as_ref().map(|f| f.size))
            .sum();
        let current_size = self
            .entries
            .get((next - 1) as usize)
            .and_then(|(_, file)| file.as_ref())
            .map_or(0, |file| file.size);
        if prefix.checked_add(offset) != Some(bytes) || offset > current_size {
            return Err(SendError::Unconfirmed(FileError::InvalidFile));
        }
        let resumed = bytes;
        progress.ready(resumed).await?;
        let (mut writer, mut reader) = stream.split();
        let chunk_limit = match writer.body_mode() {
            BodyMode::RawStream => FILE_BODY_CHUNK_BYTES,
            BodyMode::Framed => CHUNK_BYTES,
        };
        let send = async {
            for (entry, source) in &mut self.entries[(next - 1) as usize..] {
                writer.write_control(entry).await.map_err(SendError::wire)?;
                if let Some(source) = source {
                    while offset < source.size {
                        let length = (source.size - offset).min(chunk_limit as u64) as usize;
                        let block = source.read_at(offset, length).await?;
                        writer
                            .write_body_chunk(block)
                            .await
                            .map_err(SendError::wire)?;
                        offset += length as u64;
                        bytes = bytes
                            .checked_add(length as u64)
                            .filter(|b| *b <= offer.size)
                            .ok_or(FileError::InvalidFile)?;
                        progress.update(UploadProgress::Bytes {
                            sent: bytes,
                            resumed,
                        });
                    }
                }
                offset = 0;
            }
            progress.finishing().await?;
            writer.write_body_end().await.map_err(SendError::wire)?;
            writer.finish().map_err(SendError::wire)
        };
        // Observe an early rejection while writing: a receiver that rejected a
        // component will no longer drain the rest of a large tree.
        tokio::select! {
            biased;
            result = send => result?,
            reply = reader.read_control_without_timeout::<Reply>() => {
                let reply = reply.map_err(SendError::wire)?.ok_or(SendError::Unconfirmed(FileError::Interrupted))?;
                return match reply {
                    Reply::Failed { reason } => Err(SendError::reply(reason)),
                    _ => Err(SendError::Unconfirmed(FileError::InvalidFile)),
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

struct CreatedEntry {
    parent: u64,
    name: String,
    kind: TreeKind,
    identity: FileIdentity,
}

impl CreatedEntry {
    fn directory(&self) -> bool {
        matches!(self.kind, TreeKind::Directory)
    }

    fn open_owned(&self, parent: &StdFile) -> Result<StdFile, FileError> {
        let entry = fs::open_child(parent, &self.name).map_err(|_| FileError::UnknownTask)?;
        if file_identity(&entry).map_err(storage_error)? != self.identity {
            return Err(FileError::UnknownTask);
        }
        Ok(entry)
    }
}
struct Staging {
    parent: StdFile,
    root: StdFile,
    name: String,
}

impl Staging {
    fn check_name(&self, name: &str) -> Result<(), FileError> {
        let named = fs::open_child(&self.parent, name).map_err(|_| FileError::UnknownTask)?;
        if file_identity(&self.root).map_err(storage_error)? != file_identity(&named).map_err(storage_error)? {
            return Err(FileError::UnknownTask);
        }
        Ok(())
    }
}
pub(super) struct TreeSink {
    staging: Option<Staging>,
    destination: PathBuf,
    entries: Vec<CreatedEntry>,
    current: Option<File>,
    current_cursor: Option<u64>,
    saved: bool,
    retained: bool,
    manifest: Option<journal::TreeManifest>,
    pending: Option<journal::ManifestEntry>,
}
fn storage_error(error: io::Error) -> FileError {
    if error.kind() == io::ErrorKind::AlreadyExists {
        FileError::NameConflict
    } else {
        FileError::SaveFailed
    }
}
impl TreeSink {
    pub fn new(directory: &Path, name: &str) -> Result<Self, FileError> {
        fs::component(name).map_err(|_| FileError::InvalidFile)?;
        let parent = fs::open_root(directory, true).map_err(storage_error)?;
        let temp = format!(".miopunch-{:032x}.partial", rand::random::<u128>());
        let root = fs::create_dir(&parent, &temp).map_err(storage_error)?;
        Ok(Self {
            staging: Some(Staging {
                parent,
                root,
                name: temp,
            }),
            destination: directory.join(name),
            entries: Vec::new(),
            current: None,
            current_cursor: None,
            saved: false,
            retained: false,
            manifest: None,
            pending: None,
        })
    }

    pub fn with_manifest(mut self, manifest: journal::TreeManifest) -> Self {
        self.manifest = Some(manifest);
        self
    }

    pub async fn reopen(
        path: PathBuf,
        identity: FileIdentity,
        manifest: journal::TreeManifest,
        checkpoint: &ReceiveCheckpoint,
    ) -> Result<(Self, Sha256, Vec<TreeEntry>), FileError> {
        let directory = path.parent().ok_or(FileError::SaveFailed)?;
        let name = path.file_name().and_then(|name| name.to_str()).ok_or(FileError::SaveFailed)?;
        let parent = fs::open_root(directory, true).map_err(|_| FileError::UnknownTask)?;
        let root = fs::open_staging(&parent, name).map_err(|_| FileError::UnknownTask)?;
        if file_identity(&root).map_err(storage_error)? != identity {
            return Err(FileError::UnknownTask);
        }
        let mut sink = Self {
            staging: Some(Staging { parent, root, name: name.into() }),
            destination: directory.join(&checkpoint.identity.offer.name),
            entries: Vec::new(), current: None, current_cursor: None, saved: false, retained: true,
            pending: if checkpoint.current_offset.is_none() { manifest.read(checkpoint.next_entry)? } else { None },
            manifest: Some(manifest),
        };
        let mut hash = Sha256::new();
        let mut entries = Vec::new();
        let mut bytes = 0u64;
        let manifest = sink.manifest.as_ref().expect("retained tree manifest");
        for index in 1..=checkpoint.entries() {
            let record = manifest.read(index)?.ok_or(FileError::UnknownTask)?;
            let entry = record.entry;
            let identity = record.identity.ok_or(FileError::UnknownTask)?;
            if entry.id != index || entry.parent >= index {
                return Err(FileError::UnknownTask);
            }
            let created = CreatedEntry {
                parent: entry.parent, name: entry.name.clone(), kind: entry.kind.clone(), identity,
            };
            let parent = sink.directory(entry.parent)?;
            let owned = created.open_owned(&parent)?;
            let current = checkpoint.current_offset.filter(|_| index == checkpoint.entries());
            match (&entry.kind, current) {
                (TreeKind::File { size, .. }, Some(offset)) if offset <= *size => {
                    let file = fs::open_partial(&parent, &entry.name).map_err(|_| FileError::UnknownTask)?;
                    if file_identity(&file).map_err(storage_error)? != identity {
                        return Err(FileError::UnknownTask);
                    }
                    let recovered = reopen_prefix(File::from_std(file), offset, &checkpoint.prefix).await?;
                    sink.current = Some(recovered.0);
                    hash = recovered.1;
                    bytes = bytes.checked_add(offset).ok_or(FileError::SaveFailed)?;
                }
                (TreeKind::File { size, sha256 }, None) => {
                    verify_prefix(File::from_std(owned), *size, sha256).await?;
                    bytes = bytes.checked_add(*size).ok_or(FileError::SaveFailed)?;
                }
                (TreeKind::Directory, None | Some(0)) => {},
                _ => return Err(FileError::UnknownTask),
            }
            sink.entries.push(created);
            entries.push(entry);
        }
        if bytes != checkpoint.offset {
            return Err(FileError::UnknownTask);
        }
        Ok((sink, hash, entries))
    }

    pub fn clear_staging(
        path: &Path, identity: FileIdentity, manifest: journal::TreeManifest, checkpoint: &ReceiveCheckpoint,
    ) -> Result<(), FileError> {
        let directory = path.parent().ok_or(FileError::SaveFailed)?;
        let name = path.file_name().and_then(|name| name.to_str()).ok_or(FileError::SaveFailed)?;
        let parent = fs::open_root(directory, true).map_err(storage_error)?;
        match std::fs::symlink_metadata(path) {
            Ok(metadata) if !metadata.is_dir() => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(storage_error(error)),
            Ok(_) => (),
        }
        let root = match fs::open_staging(&parent, name) {
            Ok(root) => root,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(storage_error(error)),
        };
        if file_identity(&root).map_err(storage_error)? != identity {
            return Ok(()); // The former staging name is occupied by a different object.
        }
        let mut sink = Self {
            staging: Some(Staging { parent, root, name: name.into() }),
            destination: directory.join(&checkpoint.identity.offer.name),
            entries: Vec::new(), current: None, current_cursor: None, saved: false, retained: true, manifest: None, pending: None,
        };
        // Include the entry recorded before a crash between creation and checkpoint.
        // Only a positively identified manifest entry can be removed.
        for index in 1..=checkpoint.next_entry {
            let Some(record) = manifest.read(index)? else {
                if index > checkpoint.entries() { break; }
                return Err(FileError::SaveFailed);
            };
            let entry = record.entry;
            if entry.id != index || entry.parent >= index {
                return Err(FileError::SaveFailed);
            }
            let identity = match record.identity {
                Some(identity) => identity,
                None if index > checkpoint.entries() => {
                    let parent = sink.directory(entry.parent)?;
                    match fs::open_child(&parent, &entry.name) {
                        // Per `docs/specs/services/files.md`, size and filename do
                        // not prove ownership: never delete an unidentified object
                        // (even an empty file or empty directory) during clear.
                        Ok(_) => return Err(FileError::SaveFailed),
                        Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                        Err(error) => return Err(storage_error(error)),
                    }
                }
                None => return Err(FileError::SaveFailed),
            };
            sink.entries.push(CreatedEntry { parent: entry.parent, name: entry.name, kind: entry.kind, identity });
        }
        let stage = sink.staging.as_ref().expect("open staging directory");
        stage.check_name(name)?;
        // Crash recovery can see an already removed suffix. Walk backwards so
        // parents are still available for the entries that have not been removed.
        for entry in sink.entries.iter().rev() {
            let parent = match sink.directory(entry.parent) {
                Ok(parent) => parent,
                Err(FileError::UnknownTask) => continue,
                Err(reason) => return Err(reason),
            };
            match fs::remove_owned(&parent, &entry.name, entry.directory(), entry.identity) {
                Ok(true) => (),
                Ok(false) => return Err(FileError::SaveFailed),
                Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                Err(error) => return Err(storage_error(error)),
            }
        }
        fs::remove_owned(&stage.parent, name, true, identity)
            .map(|_| ()).map_err(storage_error)
    }

    pub async fn durable_checkpoint(&mut self, offset: u64) -> Result<journal::Location, FileError> {
        let stage = self.staging.as_ref().ok_or(FileError::UnknownTask)?;
        stage.check_name(&stage.name)?;
        if let Some(file) = &mut self.current {
            file.flush().await.map_err(storage_error)?;
            let length = file.metadata().await.map_err(storage_error)?.len();
            if length < offset {
                return Err(FileError::UnknownTask);
            }
            if length > offset {
                file.set_len(offset).await.map_err(storage_error)?;
            }
            file.sync_all().await.map_err(storage_error)?;
        }
        #[cfg(not(windows))]
        {
            if !self.retained {
                stage.parent.sync_all().map_err(storage_error)?;
            }
            if let Some(entry) = self.entries.last() {
                self.directory(entry.parent)?.sync_all().map_err(storage_error)?;
            }
        }
        self.location()
    }

    pub fn location(&self) -> Result<journal::Location, FileError> {
        let stage = self.staging.as_ref().ok_or(FileError::UnknownTask)?;
        Ok(journal::Location::Tree {
            path: journal::StoredPath(self.destination.with_file_name(&stage.name)),
            identity: file_identity(&stage.root).map_err(storage_error)?,
        })
    }

    pub fn retain(&mut self) {
        self.retained = true;
    }
    fn directory(&self, mut id: u64) -> Result<StdFile, FileError> {
        let mut path = Vec::new();
        while id != 0 {
            let item = self
                .entries
                .get(usize::try_from(id - 1).map_err(|_| FileError::InvalidFile)?)
                .filter(|e| e.directory())
                .ok_or(FileError::InvalidFile)?;
            path.push(item);
            id = item.parent;
        }
        let mut dir = self
            .staging
            .as_ref()
            .ok_or(FileError::SaveFailed)?
            .root
            .try_clone()
            .map_err(storage_error)?;
        for entry in path.into_iter().rev() {
            dir = entry.open_owned(&dir)?;
        }
        Ok(dir)
    }
    fn cleanup(&mut self) -> Result<(), FileError> {
        let Some(stage) = &self.staging else {
            return Ok(());
        };
        self.current.take();
        match stage.check_name(&stage.name) {
            Ok(()) => {},
            Err(FileError::UnknownTask) => {
                self.staging = None;
                return Ok(());
            }
            Err(reason) => return Err(reason),
        }
        while let Some(last) = self.entries.last() {
            let parent = self.directory(last.parent)?;
            last.open_owned(&parent)?;
            fs::remove(&parent, &last.name, last.directory()).map_err(storage_error)?;
            self.entries.pop();
        }
        fs::remove(&stage.parent, &stage.name, true).map_err(storage_error)?;
        self.staging = None;
        Ok(())
    }

    pub fn publish(&mut self, before: impl FnOnce(&Path) -> Result<(), FileError>) -> Result<String, FileError> {
        let name = self.destination.file_name().and_then(|n| n.to_str()).ok_or(FileError::InvalidFile)?;
        let stage = self.staging.as_ref().ok_or(FileError::SaveFailed)?;
        stage.check_name(&stage.name).map_err(|_| FileError::SaveFailed)?;
        before(&self.destination)?;
        fs::publish(&stage.parent, &stage.root, &stage.name, name).map_err(|error| {
            // Some Windows filesystems report AccessDenied for a directory collision.
            if error.kind() == io::ErrorKind::PermissionDenied && fs::open_child(&stage.parent, name).is_ok() {
                FileError::NameConflict
            } else {
                storage_error(error)
            }
        })?;
        #[cfg(feature = "nat-lab-test-hooks")]
        journal::commit_fence("published", name);
        stage.check_name(name).map_err(|_| FileError::SaveFailed)?;
        #[cfg(not(windows))]
        stage.parent.sync_all().map_err(storage_error)?;
        self.staging = None;
        self.entries = Vec::new();
        self.saved = true;
        Ok(name.to_owned())
    }
}
impl FileSink for TreeSink {
    fn begin_entry(&mut self, entry: &TreeEntry) -> Result<(), FileError> {
        let parent = self.directory(entry.parent)?;
        let directory = matches!(entry.kind, TreeKind::Directory);
        let pending = self.pending.take();
        if let Some(pending) = &pending {
            if pending.entry != *entry {
                return Err(FileError::UnknownTask);
            }
        } else if let Some(manifest) = &self.manifest {
            manifest.write(entry, None)?;
        }
        let reopen = |expected: Option<FileIdentity>| -> Result<StdFile, FileError> {
            let file = if directory { fs::open_staging(&parent, &entry.name) } else { fs::open_partial(&parent, &entry.name) }
                .map_err(|_| FileError::UnknownTask)?;
            if let Some(expected) = expected {
                if file_identity(&file).map_err(storage_error)? != expected {
                    return Err(FileError::UnknownTask);
                }
            } else if directory {
                if !fs::names(&file).map_err(storage_error)?.is_empty() {
                    return Err(FileError::UnknownTask);
                }
            } else {
                let metadata = file.metadata().map_err(storage_error)?;
                if !metadata.is_file() || metadata.len() != 0 {
                    return Err(FileError::UnknownTask);
                }
            }
            Ok(file)
        };
        let opened = if let Some(identity) = pending.as_ref().and_then(|pending| pending.identity) {
            reopen(Some(identity))?
        } else {
            let created = if directory { fs::create_dir(&parent, &entry.name) } else { fs::create_file(&parent, &entry.name) };
            match created {
                Ok(file) => file,
                Err(error) if pending.is_some() && (error.kind() == io::ErrorKind::AlreadyExists
                    || error.kind() == io::ErrorKind::PermissionDenied && fs::open_child(&parent, &entry.name).is_ok()) => reopen(None)?,
                Err(error) => return Err(storage_error(error)),
            }
        };
        #[cfg(feature = "nat-lab-test-hooks")]
        journal::commit_fence("tree-entry", &entry.name);
        let identity = file_identity(&opened).map_err(storage_error)?;
        self.entries.push(CreatedEntry {
            parent: entry.parent,
            name: entry.name.clone(),
            kind: entry.kind.clone(),
            identity,
        });
        if let Some(manifest) = &self.manifest {
            manifest.write(entry, Some(identity))?;
        }
        if !directory {
            self.current = Some(File::from_std(opened));
            self.current_cursor = None;
        }
        Ok(())
    }
    fn write(&mut self, offset: u64, bytes: Vec<u8>) -> FileFuture<'_, ()> {
        Box::pin(async move {
            let file = self.current.as_mut().ok_or(FileError::InvalidFile)?;
            if self.current_cursor != Some(offset) {
                self.current_cursor = None;
                file.seek(io::SeekFrom::Start(offset))
                    .await
                    .map_err(storage_error)?;
            }
            if let Err(error) = file.write_all(&bytes).await {
                self.current_cursor = None;
                return Err(storage_error(error));
            }
            self.current_cursor = Some(offset + bytes.len() as u64);
            Ok(())
        })
    }
    fn finish_entry(&mut self) -> FileFuture<'_, ()> {
        Box::pin(async move {
            if let Some(file) = self.current.as_mut() {
                file.flush().await.map_err(storage_error)?;
                file.sync_all().await.map_err(storage_error)?;
            }
            self.current.take();
            self.current_cursor = None;
            Ok(())
        })
    }
    fn checkpoint(&mut self, offset: u64) -> FileFuture<'_, ()> {
        Box::pin(async move {
            let stage = self.staging.as_ref().ok_or(FileError::UnknownTask)?;
            stage.check_name(&stage.name)?;
            if let Some(file) = &mut self.current {
                file.flush().await.map_err(storage_error)?;
                if file.metadata().await.map_err(storage_error)?.len() != offset {
                    return Err(FileError::UnknownTask);
                }
            }
            Ok(())
        })
    }
    fn resume<'a>(&'a mut self, offset: u64, prefix: &'a str) -> FileFuture<'a, ()> {
        Box::pin(async move {
            let stage = self.staging.as_ref().ok_or(FileError::UnknownTask)?;
            stage.check_name(&stage.name)?;
            for (index, entry) in self.entries.iter().enumerate() {
                let file = entry.open_owned(&self.directory(entry.parent)?)?;
                if let TreeKind::File { size, sha256 } = &entry.kind {
                    let current = self.current.is_some() && index + 1 == self.entries.len();
                    let (length, digest) = if current { (offset, prefix) } else { (*size, sha256.as_str()) };
                    verify_prefix(File::from_std(file), length, digest).await?;
                }
            }
            Ok(())
        })
    }
    fn save(&mut self) -> FileFuture<'_, String> {
        Box::pin(async move { self.publish(|_| Ok(())) })
    }
    fn local_path(&self) -> Option<&Path> {
        self.saved.then_some(&self.destination)
    }
    fn partial_path(&self) -> Option<PathBuf> {
        self.staging.as_ref().map(|stage| self.destination.with_file_name(&stage.name))
    }
    fn discard(&mut self) -> FileFuture<'_, ()> {
        Box::pin(async move {
            if let Some(file) = self.current.take() {
                self.current_cursor = None;
                drop(file.into_std().await)
            }
            self.cleanup()
        })
    }
}
impl Drop for TreeSink {
    fn drop(&mut self) {
        if !self.retained {
            let _ = self.cleanup();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn directory_receipt_requires_exclusive_publication() {
        let dest = tempdir().unwrap();
        let stage = |name| TreeSink::new(dest.path(), name).unwrap();
        let mut sink = stage("项目");
        let mut entry = TreeEntry {
            id: 1,
            parent: 0,
            name: "空目录".to_owned(),
            kind: TreeKind::Directory,
        };
        sink.begin_entry(&entry).unwrap();
        sink.finish_entry().await.unwrap();
        entry.id = 2;
        entry.name = "资料.txt".to_owned();
        entry.kind = TreeKind::File {
            size: 3,
            sha256: String::new(),
        };
        sink.begin_entry(&entry).unwrap();
        sink.write(0, b"123".to_vec()).await.unwrap();
        sink.finish_entry().await.unwrap();
        assert!(!dest.path().join("项目").exists());
        assert_eq!(sink.save().await.unwrap(), "项目");
        assert_eq!(
            std::fs::read(dest.path().join("项目/资料.txt")).unwrap(),
            b"123"
        );
        assert!(dest.path().join("项目/空目录").is_dir());

        let mut conflict = stage("项目");
        assert_eq!(conflict.save().await, Err(FileError::NameConflict));
        conflict.discard().await.unwrap();
        drop(conflict);
        let mut cancelled = stage("取消");
        entry.id = 1;
        entry.name = "未完成".into();
        cancelled.begin_entry(&entry).unwrap();
        cancelled.write(0, vec![1]).await.unwrap();
        cancelled.discard().await.unwrap();
        drop(cancelled);
        assert_eq!(std::fs::read_dir(dest.path()).unwrap().count(), 1);
    }

    #[test]
    fn clear_staging_preserves_unidentified_foreign_empty_entries_and_cleans_owned_or_absent() {
        let dest = tempdir().unwrap();
        let journal_dir = tempdir().unwrap();
        let journal = journal::Journal::open(journal_dir.path()).unwrap();

        let make_checkpoint = |task_id: &str, entries: u64, next_entry: u64| ReceiveCheckpoint {
            identity: file_transfer::TaskIdentity {
                offer: FileOffer {
                    selected_destination: false,
                    tree_entries: Some(1),
                    id: task_id.into(),
                    name: "folder".into(),
                    size: 0,
                    sha256: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
                        .into(),
                },
                peer: "peer".into(),
                guest_grant: None,
                attempts: 1,
            },
            offset: 0,
            prefix: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".into(),
            next_entry,
            current_offset: (entries > 0).then_some(0),
        };

        // 1. Foreign / unidentified empty directory and zero-byte file (manifest identity == None)
        //    must NEVER be deleted; clear_staging must fail safe with SaveFailed.
        for (task_id, kind) in [
            ("0123456789abcdef0123456789abcdef", TreeKind::Directory),
            (
                "1123456789abcdef0123456789abcdef",
                TreeKind::File {
                    size: 12,
                    sha256: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
                        .into(),
                },
            ),
        ] {
            let mut sink = TreeSink::new(dest.path(), "folder").unwrap();
            sink.retain();
            let journal::Location::Tree { path, identity } = sink.location().unwrap() else {
                panic!("expected tree location");
            };
            let entry = TreeEntry {
                id: 1,
                parent: 0,
                name: "foreign_empty".into(),
                kind: kind.clone(),
            };
            journal.tree(task_id).write(&entry, None).unwrap();
            let child = path.0.join("foreign_empty");
            match kind {
                TreeKind::Directory => std::fs::create_dir(&child).unwrap(),
                TreeKind::File { .. } => std::fs::write(&child, b"").unwrap(),
            }
            drop(sink);

            let checkpoint = make_checkpoint(task_id, 0, 1);
            let res = TreeSink::clear_staging(&path.0, identity, journal.tree(task_id), &checkpoint);
            assert_eq!(
                res,
                Err(FileError::SaveFailed),
                "unidentified empty entry must fail safe instead of deleting foreign object"
            );
            assert!(child.exists(), "foreign empty file/dir must remain intact");
            assert!(path.0.exists(), "staging root must remain intact");
        }

        // 2. Pending manifest entry with identity == None whose child was never created on disk
        //    (NotFound) clears the empty staging root cleanly.
        {
            let task_id = "2123456789abcdef0123456789abcdef";
            let mut sink = TreeSink::new(dest.path(), "folder").unwrap();
            sink.retain();
            let journal::Location::Tree { path, identity } = sink.location().unwrap() else {
                panic!("expected tree location");
            };
            let entry = TreeEntry {
                id: 1,
                parent: 0,
                name: "never_created".into(),
                kind: TreeKind::Directory,
            };
            journal.tree(task_id).write(&entry, None).unwrap();
            drop(sink);

            let checkpoint = make_checkpoint(task_id, 0, 1);
            assert_eq!(
                TreeSink::clear_staging(&path.0, identity, journal.tree(task_id), &checkpoint),
                Ok(())
            );
            assert!(!path.0.exists(), "empty staging root must be removed");
        }

        // 3. Positively identified empty directory (identity == Some) is removed cleanly.
        {
            let task_id = "3123456789abcdef0123456789abcdef";
            let mut sink = TreeSink::new(dest.path(), "folder")
                .unwrap()
                .with_manifest(journal.tree(task_id));
            sink.retain();
            let entry = TreeEntry {
                id: 1,
                parent: 0,
                name: "owned_empty".into(),
                kind: TreeKind::Directory,
            };
            sink.begin_entry(&entry).unwrap();
            let journal::Location::Tree { path, identity } = sink.location().unwrap() else {
                panic!("expected tree location");
            };
            drop(sink);

            let checkpoint = make_checkpoint(task_id, 0, 1);
            assert_eq!(
                TreeSink::clear_staging(&path.0, identity, journal.tree(task_id), &checkpoint),
                Ok(())
            );
            assert!(!path.0.exists(), "owned empty staging tree must be removed");
        }
    }
}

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
            Err(e) if e.get_ref().is_some_and(|err| err.is::<fs::TreeLimit>()) => {
                (0, Err(e.to_string()))
            }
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

struct TreeSourceEntry {
    entry: TreeEntry,
    identity: FileIdentity,
    version: Option<fs::FileVersion>,
}

pub(super) struct TreeSource {
    root: Arc<StdFile>,
    entries: Vec<TreeSourceEntry>,
    size: u64,
}
impl TreeSource {
    pub(super) fn scan_cancellable(
        root: StdFile,
        display: &Path,
        cancelled: &AtomicBool,
    ) -> io::Result<Self> {
        let mut tree = Self {
            root: Arc::new(root),
            entries: Vec::new(),
            size: 0,
        };
        // Hold only the pinned root handle while enumerating in deterministic
        // BFS order; reopen directories and files on demand so large trees
        // never exhaust per-process descriptor/handle limits.
        let mut dirs = VecDeque::from([(0u64, 0u16)]);
        while let Some((parent, depth)) = dirs.pop_front() {
            if cancelled.load(Ordering::Relaxed) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "file selection cancelled",
                ));
            }
            let dir = tree.open_directory(parent)?;
            // Only the active directory needs a display path for errors.
            let path = display.join(tree.relative_path(parent).map_err(io::Error::other)?);
            let remaining = file_transfer::MAX_TREE_ENTRIES - tree.count();
            for name in fs::names_bounded(&dir, remaining)? {
                if cancelled.load(Ordering::Relaxed) {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "file selection cancelled",
                    ));
                }
                let at_child = |e: io::Error| {
                    io::Error::new(e.kind(), format!("{}: {e}", path.join(&name).display()))
                };
                let file = fs::open_child(&dir, &name).map_err(at_child)?;
                let meta = file.metadata()?;
                fs::check_object(&meta).map_err(at_child)?;
                let identity = file_identity(&file)?;
                let id = tree.entries.len() as u64 + 1;
                let (kind, version) = if meta.is_dir() {
                    dirs.push_back((id, fs::child_directory_depth(depth)?));
                    (TreeKind::Directory, None)
                } else {
                    let size = meta.len();
                    tree.size = tree
                        .size
                        .checked_add(size)
                        .ok_or_else(|| io::Error::other("directory size overflow"))?;
                    let version = fs::FileVersion::from_handle(&file, &meta)?;
                    (
                        TreeKind::File {
                            size,
                            sha256: String::new(),
                        },
                        Some(version),
                    )
                };
                drop(file);
                tree.entries.push(TreeSourceEntry {
                    entry: TreeEntry {
                        id,
                        parent,
                        name,
                        kind,
                    },
                    identity,
                    version,
                });
            }
        }
        Ok(tree)
    }

    fn open_directory(&self, mut id: u64) -> io::Result<StdFile> {
        let mut chain = Vec::new();
        while id != 0 {
            let item = self
                .entries
                .get(usize::try_from(id - 1).map_err(|_| io::Error::other("invalid entry id"))?)
                .filter(|item| matches!(item.entry.kind, TreeKind::Directory))
                .ok_or_else(|| io::Error::other("invalid directory ancestor"))?;
            chain.push(item);
            id = item.entry.parent;
        }
        let mut dir = self.root.try_clone()?;
        for item in chain.into_iter().rev() {
            let child = fs::open_child(&dir, &item.entry.name)?;
            let meta = child.metadata()?;
            fs::check_object(&meta)?;
            if !meta.is_dir() || file_identity(&child)? != item.identity {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "source directory changed during transfer",
                ));
            }
            dir = child;
        }
        Ok(dir)
    }

    pub(super) async fn open_file(&self, index: usize) -> Result<NativeSource, FileError> {
        let item = self.entries.get(index).ok_or(FileError::SourceFailed)?;
        let expected_version = item.version.ok_or(FileError::SourceFailed)?;
        let TreeKind::File { size, .. } = item.entry.kind else {
            return Err(FileError::SourceFailed);
        };
        let root = self.root.clone();
        let name = item.entry.name.clone();
        let mut chain = Vec::new();
        let mut parent = item.entry.parent;
        while parent != 0 {
            let entry = &self.entries[parent as usize - 1];
            chain.push((entry.entry.name.clone(), entry.identity));
            parent = entry.entry.parent;
        }
        static OPEN: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(ACTIVE_TASKS);
        let permit = OPEN.acquire().await.map_err(|_| FileError::SourceFailed)?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let mut parent = root.try_clone().map_err(|_| FileError::SourceFailed)?;
            for (component, expected) in chain.into_iter().rev() {
                let child =
                    fs::open_child(&parent, &component).map_err(|_| FileError::SourceFailed)?;
                let metadata = child.metadata().map_err(|_| FileError::SourceFailed)?;
                fs::check_object(&metadata).map_err(|_| FileError::SourceFailed)?;
                if !metadata.is_dir() || file_identity(&child).ok() != Some(expected) {
                    return Err(FileError::SourceFailed);
                }
                parent = child;
            }
            let file = fs::open_child(&parent, &name).map_err(|_| FileError::SourceFailed)?;
            let meta = file.metadata().map_err(|_| FileError::SourceFailed)?;
            fs::check_object(&meta).map_err(|_| FileError::SourceFailed)?;
            if meta.is_dir() {
                return Err(FileError::SourceFailed);
            }
            let actual_version =
                fs::FileVersion::from_handle(&file, &meta).map_err(|_| FileError::SourceFailed)?;
            if actual_version != expected_version || meta.len() != size {
                return Err(FileError::SourceFailed);
            }
            Ok(NativeSource::new(File::from_std(file), size))
        })
        .await
        .map_err(|_| FileError::SourceFailed)?
    }

    pub(super) fn manifest_page(&self, start: usize, limit: usize) -> Vec<TreeEntry> {
        self.entries
            .iter()
            .skip(start)
            .take(limit)
            .map(|item| item.entry.clone())
            .collect()
    }

    pub(super) fn relative_path(&self, id: u64) -> Result<PathBuf, FileError> {
        file_transfer::tree_relative_path(&self.entries, id, |item| {
            let entry = &item.entry;
            (
                entry.parent as usize,
                entry.name.as_str(),
                matches!(entry.kind, TreeKind::Directory),
            )
        })
    }

    pub(super) fn total_size(&self) -> u64 {
        self.size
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
                .map(|item| DragEntry {
                    parent: item.entry.parent as usize,
                    name: item.entry.name.clone(),
                    size: match item.entry.kind {
                        TreeKind::Directory => None,
                        TreeKind::File { size, .. } => Some(size),
                    },
                })
                .collect(),
        )
    }

    pub async fn prepare(&mut self) -> Result<String, FileError> {
        let mut digest = Sha256::new();
        for index in 0..self.entries.len() {
            if let TreeKind::File { size, .. } = self.entries[index].entry.kind {
                let mut source = self.open_file(index).await?;
                let hash = file_transfer::source_digest(&mut source, size).await?;
                if let TreeKind::File { sha256, .. } = &mut self.entries[index].entry.kind {
                    *sha256 = hash;
                }
            }
            file_transfer::update_tree_digest(&mut digest, &self.entries[index].entry);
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
            .filter_map(|item| match item.entry.kind {
                TreeKind::File { size, .. } => Some(size),
                TreeKind::Directory => None,
            })
            .sum();
        let current_size =
            self.entries
                .get((next - 1) as usize)
                .map_or(0, |item| match item.entry.kind {
                    TreeKind::File { size, .. } => size,
                    TreeKind::Directory => 0,
                });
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
            for index in (next - 1) as usize..self.entries.len() {
                let entry = &self.entries[index].entry;
                writer.write_control(entry).await.map_err(SendError::wire)?;
                if let TreeKind::File { size, .. } = entry.kind {
                    let mut source = self.open_file(index).await?;
                    while offset < size {
                        let length = (size - offset).min(chunk_limit as u64) as usize;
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

#[derive(Clone)]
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
        if file_identity(&self.root).map_err(storage_error)?
            != file_identity(&named).map_err(storage_error)?
        {
            return Err(FileError::UnknownTask);
        }
        Ok(())
    }
}
pub(super) struct TreeSink {
    staging: Option<Arc<Staging>>,
    destination: PathBuf,
    max_name: usize,
    entries: Vec<CreatedEntry>,
    current: Option<File>,
    current_cursor: Option<u64>,
    synced: Option<u64>,
    pub(super) publication: super::Publication,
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
        let max_name = super::native_name_limit(&parent).map_err(storage_error)?;
        if super::NATIVE_NAME_UNITS.len(name) > max_name {
            return Err(FileError::InvalidFile);
        }
        let temp = format!(".miocube-{:032x}.partial", rand::random::<u128>());
        let root = fs::create_dir(&parent, &temp).map_err(storage_error)?;
        Ok(Self {
            staging: Some(Arc::new(Staging {
                parent,
                root,
                name: temp,
            })),
            destination: directory.join(name),
            max_name,
            entries: Vec::new(),
            current: None,
            current_cursor: None,
            synced: None,
            publication: super::Publication::Staged,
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
        let checkpoint_owned = checkpoint.clone();
        let mut sink = tokio::task::spawn_blocking(move || {
            let checkpoint = &checkpoint_owned;
            let directory = path.parent().ok_or(FileError::SaveFailed)?;
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or(FileError::SaveFailed)?;
            let parent = fs::open_root(directory, true).map_err(|_| FileError::UnknownTask)?;
            let max_name = super::native_name_limit(&parent).map_err(storage_error)?;
            let root = fs::open_staging(&parent, name).map_err(|_| FileError::UnknownTask)?;
            if file_identity(&root).map_err(storage_error)? != identity {
                return Err(FileError::UnknownTask);
            }
            Ok::<_, FileError>(Self {
                staging: Some(Arc::new(Staging {
                    parent,
                    root,
                    name: name.into(),
                })),
                destination: directory.join(&checkpoint.identity.offer.name),
                max_name,
                entries: Vec::new(),
                current: None,
                current_cursor: None,
                synced: None,
                publication: super::Publication::Staged,
                retained: true,
                pending: if checkpoint.current_offset.is_none() {
                    manifest.read(checkpoint.next_entry)?
                } else {
                    None
                },
                manifest: Some(manifest),
            })
        })
        .await
        .map_err(|_| FileError::SaveFailed)??;
        let mut hash = Sha256::new();
        let mut entries = Vec::new();
        let mut bytes = 0u64;
        let manifest = sink
            .manifest
            .as_ref()
            .expect("retained tree manifest")
            .clone();
        let mut page = Vec::new().into_iter();
        for index in 1..=checkpoint.entries() {
            if page.len() == 0 {
                page = manifest
                    .page(index, checkpoint.entries())
                    .await?
                    .into_iter();
            }
            let record = page.next().ok_or(FileError::UnknownTask)?;
            let entry = record.entry;
            let identity = record.identity.ok_or(FileError::UnknownTask)?;
            if entry.id != index || entry.parent >= index {
                return Err(FileError::UnknownTask);
            }
            let created = CreatedEntry {
                parent: entry.parent,
                name: entry.name.clone(),
                kind: entry.kind.clone(),
                identity,
            };
            let (restored, created, owned, parent) = tokio::task::spawn_blocking(move || {
                let parent = sink.directory(created.parent)?;
                let owned = created.open_owned(&parent)?;
                Ok::<_, FileError>((sink, created, owned, parent))
            })
            .await
            .map_err(|_| FileError::SaveFailed)??;
            sink = restored;
            let current = checkpoint
                .current_offset
                .filter(|_| index == checkpoint.entries());
            match (&entry.kind, current) {
                (TreeKind::File { size, .. }, Some(offset)) if offset <= *size => {
                    let name = entry.name.clone();
                    let file = tokio::task::spawn_blocking(move || {
                        let file =
                            fs::open_partial(&parent, &name).map_err(|_| FileError::UnknownTask)?;
                        if file_identity(&file).map_err(storage_error)? != identity {
                            return Err(FileError::UnknownTask);
                        }
                        Ok::<_, FileError>(file)
                    })
                    .await
                    .map_err(|_| FileError::SaveFailed)??;
                    let recovered =
                        reopen_prefix(File::from_std(file), offset, &checkpoint.prefix).await?;
                    sink.current = Some(recovered.0);
                    hash = recovered.1;
                    bytes = bytes.checked_add(offset).ok_or(FileError::SaveFailed)?;
                }
                (TreeKind::File { size, sha256 }, None) => {
                    verify_prefix(File::from_std(owned), *size, sha256).await?;
                    bytes = bytes.checked_add(*size).ok_or(FileError::SaveFailed)?;
                }
                (TreeKind::Directory, None | Some(0)) => {}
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

    #[cfg(test)]
    pub fn clear_staging(
        path: &Path,
        identity: FileIdentity,
        manifest: journal::TreeManifest,
        checkpoint: &ReceiveCheckpoint,
    ) -> Result<(), FileError> {
        Self::clear_staging_with(path, identity, checkpoint, |index| manifest.read(index))
    }

    pub(super) fn clear_staging_with(
        path: &Path,
        identity: FileIdentity,
        checkpoint: &ReceiveCheckpoint,
        mut read_entry: impl FnMut(u64) -> Result<Option<journal::ManifestEntry>, FileError>,
    ) -> Result<(), FileError> {
        let directory = path.parent().ok_or(FileError::SaveFailed)?;
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(FileError::SaveFailed)?;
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
            staging: Some(Arc::new(Staging {
                parent,
                root,
                name: name.into(),
            })),
            destination: directory.join(&checkpoint.identity.offer.name),
            max_name: 0,
            entries: Vec::new(),
            current: None,
            current_cursor: None,
            synced: None,
            publication: super::Publication::Staged,
            retained: true,
            manifest: None,
            pending: None,
        };
        // Include the entry recorded before a crash between creation and checkpoint.
        // Only a positively identified manifest entry can be removed.
        for index in 1..=checkpoint.next_entry {
            let Some(record) = read_entry(index)? else {
                if index > checkpoint.entries() {
                    break;
                }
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
            sink.entries.push(CreatedEntry {
                parent: entry.parent,
                name: entry.name,
                kind: entry.kind,
                identity,
            });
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
            .map(|_| ())
            .map_err(storage_error)
    }

    pub async fn durable_checkpoint(
        &mut self,
        offset: u64,
    ) -> Result<journal::Location, FileError> {
        let stage = self.staging.clone().ok_or(FileError::UnknownTask)?;
        let first = !self.retained;
        let identity = tokio::task::spawn_blocking(move || {
            stage.check_name(&stage.name)?;
            if first {
                #[cfg(not(windows))]
                stage.parent.sync_all().map_err(storage_error)?;
            }
            file_identity(&stage.root).map_err(storage_error)
        })
        .await
        .map_err(|_| FileError::SaveFailed)??;
        if let Some(file) = &mut self.current {
            file.flush().await.map_err(storage_error)?;
            let length = file.metadata().await.map_err(storage_error)?.len();
            if length < offset {
                return Err(FileError::UnknownTask);
            }
            if length > offset {
                file.set_len(offset).await.map_err(storage_error)?;
            }
            if self.synced != Some(offset) || length != offset {
                file.sync_all().await.map_err(storage_error)?;
                self.synced = Some(offset);
            }
        }
        Ok(journal::Location::Tree {
            path: journal::StoredPath(self.partial_path().ok_or(FileError::UnknownTask)?),
            identity,
        })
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
    fn directory_chain(&self, mut id: u64) -> Result<Vec<&CreatedEntry>, FileError> {
        let mut path = Vec::new();
        while id != 0 {
            if path.len() >= usize::from(file_transfer::MAX_TREE_DEPTH) {
                return Err(FileError::InvalidFile);
            }
            let item = self
                .entries
                .get(usize::try_from(id - 1).map_err(|_| FileError::InvalidFile)?)
                .filter(|e| e.directory())
                .ok_or(FileError::InvalidFile)?;
            path.push(item);
            id = item.parent;
        }
        Ok(path)
    }

    fn directory(&self, id: u64) -> Result<StdFile, FileError> {
        let mut dir = self
            .staging
            .as_ref()
            .ok_or(FileError::SaveFailed)?
            .root
            .try_clone()
            .map_err(storage_error)?;
        for entry in self.directory_chain(id)?.into_iter().rev() {
            dir = entry.open_owned(&dir)?;
        }
        Ok(dir)
    }

    async fn checked_stage(&self) -> Result<Arc<Staging>, FileError> {
        let stage = self.staging.clone().ok_or(FileError::UnknownTask)?;
        tokio::task::spawn_blocking(move || {
            stage.check_name(&stage.name)?;
            Ok(stage)
        })
        .await
        .map_err(|_| FileError::SaveFailed)?
    }

    pub(super) async fn close_current(&mut self) {
        if let Some(file) = self.current.take() {
            self.current_cursor = None;
            drop(file.into_std().await)
        }
    }

    pub(super) fn cleanup(&mut self) -> Result<(), FileError> {
        if self.publication != super::Publication::Staged {
            return Err(FileError::SaveFailed);
        }
        let Some(stage) = &self.staging else {
            return Ok(());
        };
        self.current.take();
        match stage.check_name(&stage.name) {
            Ok(()) => {}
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

    // A verified body proves what arrived, not what the directory contains.
    // Key by parent index and exact name; each parent is reopened relative to
    // the pinned root and checked against its registered object identity.
    fn verify_inventory(&self, cancel: &CancellationToken) -> Result<(), FileError> {
        let expected = self.entries.iter().map(|entry| {
            let size = match entry.kind {
                TreeKind::Directory => None,
                TreeKind::File { size, .. } => Some(size),
            };
            ((entry.parent, entry.name.clone()), (entry.identity, size))
        });
        let mut inventory = file_transfer::TreeInventory::new(expected)?;
        let mut remaining = self.entries.len() as u64;
        let directories = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.directory())
            .map(|(index, _)| index as u64 + 1);
        for parent in std::iter::once(0).chain(directories) {
            if cancel.is_cancelled() {
                return Err(FileError::Interrupted);
            }
            let dir = self.directory(parent)?;
            let names =
                fs::names_bounded(&dir, remaining).map_err(|_| FileError::IntegrityMismatch)?;
            remaining -= names.len() as u64;
            for name in names {
                if cancel.is_cancelled() {
                    return Err(FileError::Interrupted);
                }
                let child =
                    fs::open_child(&dir, &name).map_err(|_| FileError::IntegrityMismatch)?;
                let metadata = child.metadata().map_err(storage_error)?;
                fs::check_object(&metadata).map_err(|_| FileError::IntegrityMismatch)?;
                let identity = file_identity(&child).map_err(storage_error)?;
                let size = metadata.is_file().then_some(metadata.len());
                inventory.observe(&(parent, name), &(identity, size))?;
            }
        }
        inventory.finish()
    }

    pub fn publish(
        &mut self,
        cancel: &CancellationToken,
        mut before: impl FnMut(&Path) -> Result<(), FileError>,
    ) -> Result<String, FileError> {
        let location = self.location()?;
        let original = self
            .destination
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or(FileError::InvalidFile)?
            .to_owned();
        let parent_dir = self
            .destination
            .parent()
            .ok_or(FileError::SaveFailed)?
            .to_owned();
        let stage = self.staging.as_ref().ok_or(FileError::SaveFailed)?;
        stage
            .check_name(&stage.name)
            .map_err(|_| FileError::SaveFailed)?;
        self.verify_inventory(cancel)?;
        let mut published = None;
        for candidate in
            super::publication_names(&original, self.max_name, super::NATIVE_NAME_UNITS, || {
                stage.parent.try_clone()
            })
        {
            fs::component(&candidate).map_err(|_| FileError::InvalidFile)?;
            let destination = parent_dir.join(&candidate);
            match std::fs::symlink_metadata(&destination) {
                Ok(_) => continue,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(storage_error(error)),
            }
            if cancel.is_cancelled() {
                return Err(FileError::Interrupted);
            }
            before(&destination)?;
            match fs::publish(&stage.parent, &stage.root, &stage.name, &candidate) {
                Ok(()) => {
                    self.publication = super::Publication::Unconfirmed;
                    #[cfg(feature = "nat-lab-test-hooks")]
                    journal::commit_fence("published", &candidate);
                    published = Some((candidate, destination));
                    break;
                }
                Err(error)
                    if error.kind() == io::ErrorKind::AlreadyExists
                        || (error.kind() == io::ErrorKind::PermissionDenied
                            && (fs::open_child(&stage.parent, &candidate).is_ok()
                                || std::fs::symlink_metadata(&destination).is_ok())) =>
                {
                    continue;
                }
                Err(error) => return Err(storage_error(error)),
            }
        }
        let (name, destination) = published.ok_or(FileError::SaveFailed)?;
        stage.check_name(&name).map_err(|_| FileError::SaveFailed)?;
        journal::confirm_publication(&location, &destination, 0)?;
        self.destination = destination;
        self.staging = None;
        self.entries = Vec::new();
        self.publication = super::Publication::Durable;
        Ok(name)
    }
}
impl FileSink for TreeSink {
    fn verify_tree(&mut self) -> FileFuture<'_, ()> {
        // The full check runs in publish, under the same blocking owner as
        // before_publish and rename. Never carry a stale "verified" flag.
        Box::pin(async move {
            if self.current.is_some() || self.pending.is_some() {
                return Err(FileError::IntegrityMismatch);
            }
            Ok(())
        })
    }

    fn begin_entry(&mut self, entry: &TreeEntry) -> Result<(), FileError> {
        fs::component(&entry.name).map_err(|_| FileError::InvalidFile)?;
        if super::NATIVE_NAME_UNITS.len(&entry.name) > self.max_name {
            return Err(FileError::InvalidFile);
        }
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
        let opened = if let Some(expected) = pending.as_ref().and_then(|pending| pending.identity) {
            let file = if directory {
                fs::open_staging(&parent, &entry.name)
            } else {
                fs::open_partial(&parent, &entry.name)
            }
            .map_err(|_| FileError::UnknownTask)?;
            if file_identity(&file).map_err(storage_error)? != expected {
                return Err(FileError::UnknownTask);
            }
            file
        } else {
            let created = if directory {
                fs::create_dir(&parent, &entry.name)
            } else {
                fs::create_file(&parent, &entry.name)
            };
            match created {
                Ok(file) => file,
                Err(error)
                    if pending.is_some()
                        && (error.kind() == io::ErrorKind::AlreadyExists
                            || (error.kind() == io::ErrorKind::PermissionDenied
                                && fs::open_child(&parent, &entry.name).is_ok())) =>
                {
                    // Per `docs/specs/services/files.md`, filename and zero length
                    // never prove ownership: refuse to adopt an unidentified object
                    // and leave it intact on disk.
                    self.pending = pending;
                    return Err(FileError::SaveFailed);
                }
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
            // Directory contents change at creation, not on every data fence.
            #[cfg(not(windows))]
            parent.sync_all().map_err(storage_error)?;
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
            self.synced = None;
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
                if self.synced.is_none() {
                    file.sync_all().await.map_err(storage_error)?;
                }
            }
            self.synced = None;
            self.current.take();
            self.current_cursor = None;
            Ok(())
        })
    }
    fn checkpoint(&mut self, offset: u64) -> FileFuture<'_, ()> {
        Box::pin(async move {
            self.checked_stage().await?;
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
            let stage = self.checked_stage().await?;
            for (index, entry) in self.entries.iter().enumerate() {
                let chain: Vec<_> = self
                    .directory_chain(entry.parent)?
                    .into_iter()
                    .cloned()
                    .collect();
                let root = stage.clone();
                let leaf = entry.clone();
                let file = tokio::task::spawn_blocking(move || {
                    let mut parent = root.root.try_clone().map_err(storage_error)?;
                    for child in chain.into_iter().rev() {
                        parent = child.open_owned(&parent)?;
                    }
                    leaf.open_owned(&parent)
                })
                .await
                .map_err(|_| FileError::SaveFailed)??;
                if let TreeKind::File { size, sha256 } = &entry.kind {
                    let current = self.current.is_some() && index + 1 == self.entries.len();
                    let (length, digest) = if current {
                        (offset, prefix)
                    } else {
                        (*size, sha256.as_str())
                    };
                    verify_prefix(File::from_std(file), length, digest).await?;
                }
            }
            Ok(())
        })
    }
    fn save(&mut self) -> FileFuture<'_, String> {
        Box::pin(async move { self.publish(&CancellationToken::new(), |_| Ok(())) })
    }
    fn local_path(&self) -> Option<&Path> {
        (self.publication == super::Publication::Durable).then_some(&self.destination)
    }
    fn partial_path(&self) -> Option<PathBuf> {
        self.staging
            .as_ref()
            .map(|stage| self.destination.with_file_name(&stage.name))
    }
    fn discard(&mut self) -> FileFuture<'_, ()> {
        Box::pin(async move {
            self.close_current().await;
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
        assert_eq!(sink.local_path(), Some(dest.path().join("项目").as_path()));
        assert_eq!(
            std::fs::read(dest.path().join("项目/资料.txt")).unwrap(),
            b"123"
        );
        assert!(dest.path().join("项目/空目录").is_dir());

        let mut second = stage("项目");
        entry.id = 1;
        entry.name = "副本.txt".into();
        entry.kind = TreeKind::File {
            size: 3,
            sha256: String::new(),
        };
        second.begin_entry(&entry).unwrap();
        second.write(0, b"456".to_vec()).await.unwrap();
        second.finish_entry().await.unwrap();
        assert_eq!(second.save().await.unwrap(), "项目 (2)");
        assert_eq!(
            second.local_path(),
            Some(dest.path().join("项目 (2)").as_path())
        );
        assert_eq!(
            std::fs::read(dest.path().join("项目/资料.txt")).unwrap(),
            b"123"
        );
        assert_eq!(
            std::fs::read(dest.path().join("项目 (2)/副本.txt")).unwrap(),
            b"456"
        );

        let mut third = stage("项目");
        assert_eq!(third.save().await.unwrap(), "项目 (3)");
        assert_eq!(
            third.local_path(),
            Some(dest.path().join("项目 (3)").as_path())
        );

        let mut cancelled = stage("取消");
        entry.id = 1;
        entry.name = "未完成".into();
        cancelled.begin_entry(&entry).unwrap();
        cancelled.write(0, vec![1]).await.unwrap();
        cancelled.discard().await.unwrap();
        drop(cancelled);
        assert_eq!(std::fs::read_dir(dest.path()).unwrap().count(), 3);

        // Invalid or oversized directory names fail before creating any staging directory.
        assert_eq!(
            TreeSink::new(dest.path(), "../escape").err(),
            Some(FileError::InvalidFile)
        );
        assert_eq!(
            TreeSink::new(dest.path(), "a/b").err(),
            Some(FileError::InvalidFile)
        );
        assert_eq!(
            TreeSink::new(dest.path(), &"x".repeat(file_transfer::MAX_BASENAME + 1)).err(),
            Some(FileError::InvalidFile)
        );
        assert_eq!(std::fs::read_dir(dest.path()).unwrap().count(), 3);
    }

    #[tokio::test]
    async fn publication_checks_the_actual_tree_before_writing_intent_hot_and_cold() {
        for reopen in [false, true] {
            let dest = tempdir().unwrap();
            let profile = tempdir().unwrap();
            let journal = journal::Journal::open(profile.path()).unwrap();
            let id = NativeFiles::new_task_id();
            let mut sink = TreeSink::new(dest.path(), "folder")
                .unwrap()
                .with_manifest(journal.tree(&id));
            sink.retain();
            sink.begin_entry(&TreeEntry {
                id: 1,
                parent: 0,
                name: "empty".into(),
                kind: TreeKind::Directory,
            })
            .unwrap();
            sink.finish_entry().await.unwrap();
            let journal::Location::Tree { path, identity } = sink.location().unwrap() else {
                unreachable!()
            };
            let foreign = path.0.join("empty/notes.txt");
            std::fs::write(&foreign, b"foreign").unwrap();
            let prefix = hex::encode(Sha256::digest([]));
            if reopen {
                drop(sink);
                let checkpoint = ReceiveCheckpoint {
                    identity: file_transfer::TaskIdentity {
                        offer: FileOffer {
                            id: id.clone(),
                            name: "folder".into(),
                            tree_entries: Some(1),
                            selected_destination: false,
                            size: 0,
                            sha256: prefix.clone(),
                        },
                        attempts: 1,
                        peer: iroh::SecretKey::generate().public().to_string(),
                        guest_grant: None,
                    },
                    offset: 0,
                    prefix,
                    next_entry: 2,
                    current_offset: None,
                };
                sink = TreeSink::reopen(path.0, identity, journal.tree(&id), &checkpoint)
                    .await
                    .unwrap()
                    .0;
            } else {
                sink.resume(0, &prefix).await.unwrap();
            }
            assert_eq!(
                sink.publish(&CancellationToken::new(), |_| panic!("unexpected intent")),
                Err(FileError::IntegrityMismatch)
            );
            assert!(!dest.path().join("folder").exists());
            assert!(sink.discard().await.is_err());
            assert_eq!(std::fs::read(foreign).unwrap(), b"foreign");
        }
    }

    #[tokio::test]
    async fn directory_publication_rejects_missing_or_replaced_children() {
        let dest = tempdir().unwrap();
        let mut sink = TreeSink::new(dest.path(), "folder").unwrap();
        sink.begin_entry(&TreeEntry {
            id: 1,
            parent: 0,
            name: "file".into(),
            kind: TreeKind::File {
                size: 0,
                sha256: hex::encode(Sha256::digest([])),
            },
        })
        .unwrap();
        sink.finish_entry().await.unwrap();
        let child = sink.partial_path().unwrap().join("file");
        std::fs::rename(&child, dest.path().join("detached")).unwrap();
        assert_eq!(sink.save().await, Err(FileError::IntegrityMismatch));
        std::fs::write(&child, []).unwrap();
        assert_eq!(sink.save().await, Err(FileError::IntegrityMismatch));
        drop(sink);
        assert!(child.is_file());
        assert!(!dest.path().join("folder").exists());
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
            let res =
                TreeSink::clear_staging(&path.0, identity, journal.tree(task_id), &checkpoint);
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

    #[tokio::test]
    async fn reopen_begin_entry_refuses_to_adopt_unidentified_foreign_empty_entries() {
        let dest = tempdir().unwrap();
        let journal_dir = tempdir().unwrap();
        let journal = journal::Journal::open(journal_dir.path()).unwrap();

        let make_checkpoint = |task_id: &str| ReceiveCheckpoint {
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
            next_entry: 1,
            current_offset: None,
        };

        // Foreign zero-byte file and foreign empty dir with manifest identity == None
        // must never be adopted by begin_entry during recovery.
        for (task_id, kind) in [
            ("4123456789abcdef0123456789abcdef", TreeKind::Directory),
            (
                "5123456789abcdef0123456789abcdef",
                TreeKind::File {
                    size: 4,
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
                name: "foreign_zero".into(),
                kind: kind.clone(),
            };
            journal.tree(task_id).write(&entry, None).unwrap();
            let child = path.0.join("foreign_zero");
            match kind {
                TreeKind::Directory => std::fs::create_dir(&child).unwrap(),
                TreeKind::File { .. } => std::fs::write(&child, b"").unwrap(),
            }
            drop(sink);

            let checkpoint = make_checkpoint(task_id);
            let (mut reopened, _, _) =
                TreeSink::reopen(path.0.clone(), identity, journal.tree(task_id), &checkpoint)
                    .await
                    .unwrap();
            assert_eq!(
                reopened.begin_entry(&entry),
                Err(FileError::SaveFailed),
                "begin_entry must refuse to adopt unidentified empty object"
            );
            assert_eq!(
                journal.tree(task_id).read(1).unwrap().unwrap().identity,
                None,
                "manifest must not record foreign object identity"
            );
            assert!(child.exists(), "foreign empty object must remain intact");
        }

        // Pending manifest entry with identity == None when path does not exist on disk
        // succeeds via exclusive creation.
        {
            let task_id = "6123456789abcdef0123456789abcdef";
            let mut sink = TreeSink::new(dest.path(), "folder").unwrap();
            sink.retain();
            let journal::Location::Tree { path, identity } = sink.location().unwrap() else {
                panic!("expected tree location");
            };
            let entry = TreeEntry {
                id: 1,
                parent: 0,
                name: "fresh_child.txt".into(),
                kind: TreeKind::File {
                    size: 3,
                    sha256: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
                        .into(),
                },
            };
            journal.tree(task_id).write(&entry, None).unwrap();
            drop(sink);

            let checkpoint = make_checkpoint(task_id);
            let (mut reopened, _, _) =
                TreeSink::reopen(path.0.clone(), identity, journal.tree(task_id), &checkpoint)
                    .await
                    .unwrap();
            reopened.begin_entry(&entry).unwrap();
            assert!(
                journal
                    .tree(task_id)
                    .read(1)
                    .unwrap()
                    .unwrap()
                    .identity
                    .is_some()
            );
        }
    }

    #[test]
    fn directory_at_depth_128_accepts_a_file_but_not_a_subdirectory() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("tree");
        std::fs::create_dir(&root).unwrap();
        let mut parent = fs::open_root(&root, true).unwrap();
        for _ in 0..128 {
            parent = fs::create_dir(&parent, "d").unwrap();
        }
        fs::create_file(&parent, "leaf").unwrap();
        let Outgoing::Directory(tree) = Root::select(root.clone()).unwrap().source.unwrap() else {
            panic!("expected directory source");
        };
        assert_eq!(tree.count(), 129);
        let leaf = &tree.entries[128].entry;
        assert_eq!(
            (leaf.id, leaf.parent, leaf.name.as_str()),
            (129, 128, "leaf")
        );
        assert!(matches!(leaf.kind, TreeKind::File { .. }));
        let expected = (0..128).map(|_| "d").chain(["leaf"]).collect::<PathBuf>();
        assert_eq!(tree.relative_path(leaf.id).unwrap(), expected);

        fs::create_dir(&parent, "extra").unwrap();
        assert_eq!(
            Root::select(root).unwrap().source.err().as_deref(),
            Some("子目录超过 128 层，请从更深一级的目录开始分享")
        );
    }

    #[tokio::test]
    async fn tree_source_verifies_file_version_on_demand() {
        let tmp = tempdir().unwrap();
        let normal_root = tmp.path().join("normal");
        std::fs::create_dir_all(normal_root.join("sub")).unwrap();
        let file_a = normal_root.join("sub/a.txt");
        let file_b = normal_root.join("b.txt");
        std::fs::write(&file_a, b"alpha").unwrap();
        std::fs::write(&file_b, b"beta").unwrap();

        let selected = Root::select(normal_root).unwrap();
        let Outgoing::Directory(mut tree) = selected.source.unwrap() else {
            panic!("expected directory source");
        };
        assert_eq!(tree.count(), 3);
        let digest = tree.prepare().await.unwrap();
        assert_eq!(digest.len(), 64);

        // Modifying a file after scan must cause on-demand open to fail with SourceFailed.
        std::fs::write(&file_a, b"alpha-modified").unwrap();
        assert_eq!(tree.prepare().await, Err(FileError::SourceFailed));
    }
}

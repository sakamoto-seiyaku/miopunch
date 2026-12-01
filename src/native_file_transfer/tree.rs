use super::{tree_fs as fs, *};
use crate::{
    data_stream::DataStream,
    file_transfer::{TreeEntry, TreeKind, UploadProgress},
};
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    fs::File as StdFile,
    io,
    path::{Path, PathBuf},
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
}
impl Root {
    pub fn select(path: PathBuf) -> io::Result<Self> {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| io::Error::other("missing filename"))?
            .to_owned();
        let selected = Self::open(&path, &name);
        let (size, source) = match selected {
            Ok((size, source)) => (size, Ok(source)),
            Err(e) => (0, Err(format!("{}: {e}", path.display()))),
        };
        Ok(Self {
            task_id: NativeFiles::new_task_id(),
            name,
            size,
            source,
        })
    }
    fn open(path: &Path, name: &str) -> io::Result<(u64, Outgoing<NativeSource>)> {
        fs::component(name)?;
        let file = fs::open_root(path, false)?;
        let meta = file.metadata()?;
        if meta.is_dir() {
            let tree = TreeSource::scan(file, path)?;
            Ok((tree.size, Outgoing::Directory(tree)))
        } else {
            Ok((
                meta.len(),
                Outgoing::File(NativeSource {
                    file: File::from_std(file),
                    size: meta.len(),
                }),
            ))
        }
    }
}

pub(super) struct TreeSource {
    entries: Vec<(TreeEntry, Option<NativeSource>)>,
    size: u64,
}
impl TreeSource {
    fn scan(root: StdFile, display: &Path) -> io::Result<Self> {
        let mut tree = Self {
            entries: Vec::new(),
            size: 0,
        };
        let mut dirs = VecDeque::from([(0, root, display.to_owned())]);
        while let Some((parent, dir, path)) = dirs.pop_front() {
            for name in fs::names(&dir)? {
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
                        Some(NativeSource {
                            file: File::from_std(file),
                            size,
                        }),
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
        mut stream: DataStream,
        offer: &FileOffer,
        mut progress: impl FnMut(UploadProgress),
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
        progress(UploadProgress::Bytes {
            sent: bytes,
            resumed,
        });
        let (mut writer, mut reader) = stream.split();
        let send = async {
            for (entry, source) in &mut self.entries[(next - 1) as usize..] {
                writer.write_control(entry).await.map_err(SendError::wire)?;
                if let Some(source) = source {
                    while offset < source.size {
                        let length = (source.size - offset).min(CHUNK_BYTES as u64) as usize;
                        let block = source.read_at(offset, length).await?;
                        writer.write_chunk(&block).await.map_err(SendError::wire)?;
                        offset += length as u64;
                        bytes = bytes
                            .checked_add(length as u64)
                            .filter(|b| *b <= offer.size)
                            .ok_or(FileError::InvalidFile)?;
                        progress(UploadProgress::Bytes {
                            sent: bytes,
                            resumed,
                        });
                    }
                }
                offset = 0;
            }
            progress(UploadProgress::Finishing);
            writer.write_chunk(&[]).await.map_err(SendError::wire)?;
            writer.finish().map_err(SendError::wire)
        };
        // Observe an early rejection while writing: a receiver that rejected a
        // component will no longer drain the rest of a large tree.
        tokio::select! {
            biased;
            result=send=>result?,
            reply=reader.read_chunk_without_timeout()=> {
                let record=reply.map_err(SendError::wire)?.ok_or(SendError::Unconfirmed(FileError::Interrupted))?;
                return match crate::data_stream::decode_control::<Reply>(&record){
                    Ok(Reply::Failed { reason }) => Err(SendError::reply(reason)),
                    _ => Err(SendError::Unconfirmed(FileError::InvalidFile)),
                }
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
    saved: bool,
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
            saved: false,
        })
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
}
impl FileSink for TreeSink {
    fn begin_entry(&mut self, entry: &TreeEntry) -> Result<(), FileError> {
        let parent = self.directory(entry.parent)?;
        let directory = matches!(entry.kind, TreeKind::Directory);
        let opened = if directory {
            fs::create_dir(&parent, &entry.name).map_err(storage_error)?;
            fs::open_child(&parent, &entry.name).map_err(storage_error)?
        } else {
            fs::create_file(&parent, &entry.name).map_err(storage_error)?
        };
        self.entries.push(CreatedEntry {
            parent: entry.parent,
            name: entry.name.clone(),
            kind: entry.kind.clone(),
            identity: file_identity(&opened).map_err(storage_error)?,
        });
        if !directory {
            self.current = Some(File::from_std(opened));
        }
        Ok(())
    }
    fn write(&mut self, offset: u64, bytes: Vec<u8>) -> FileFuture<'_, ()> {
        Box::pin(async move {
            let file = self.current.as_mut().ok_or(FileError::InvalidFile)?;
            file.seek(io::SeekFrom::Start(offset))
                .await
                .map_err(storage_error)?;
            file.write_all(&bytes).await.map_err(storage_error)
        })
    }
    fn finish_entry(&mut self) -> FileFuture<'_, ()> {
        Box::pin(async move {
            if let Some(file) = self.current.as_mut() {
                file.flush().await.map_err(storage_error)?;
                file.sync_all().await.map_err(storage_error)?;
            }
            self.current.take();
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
        Box::pin(async move {
            let name = self
                .destination
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or(FileError::InvalidFile)?;
            let stage = self.staging.as_ref().ok_or(FileError::SaveFailed)?;
            stage.check_name(&stage.name).map_err(|_| FileError::SaveFailed)?;
            fs::publish(&stage.parent, &stage.root, &stage.name, name).map_err(|error| {
                // Some Windows filesystems report AccessDenied for a directory collision.
                if error.kind() == io::ErrorKind::PermissionDenied
                    && fs::open_child(&stage.parent, name).is_ok()
                {
                    FileError::NameConflict
                } else {
                    storage_error(error)
                }
            })?;
            stage.check_name(name).map_err(|_| FileError::SaveFailed)?;
            self.staging = None;
            self.entries = Vec::new();
            self.saved = true;
            Ok(name.to_owned())
        })
    }
    fn local_path(&self) -> Option<&Path> {
        self.saved.then_some(&self.destination)
    }
    fn discard(&mut self) -> FileFuture<'_, ()> {
        Box::pin(async move {
            if let Some(file) = self.current.take() {
                drop(file.into_std().await)
            }
            self.cleanup()
        })
    }
}
impl Drop for TreeSink {
    fn drop(&mut self) {
        let _ = self.cleanup();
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
}

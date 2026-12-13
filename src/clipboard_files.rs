//! Safe on-demand scanning and handle-relative opening for clipboard file selections.
use crate::{
    clipboard::{
        ClipboardError, FileSelectionEntry, FileSelectionManifest, MAX_FILE_SELECTION_ENTRIES,
        MAX_FILE_SELECTION_PATH_UTF16, warn_file_failure,
    },
    native_file_transfer::tree_fs,
};
use std::{
    collections::{HashMap, VecDeque},
    fs::File,
    io,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

/// Upper bound on directory handles held pinned by one clipboard selection.
/// Regular files share their parent directory handle; selections spanning more
/// than this many distinct directories reopen component-by-component safely.
const MAX_PINNED_ROOT_HANDLES: usize = 64;

#[derive(Clone, Debug)]
enum DirAnchor {
    Handle(Arc<File>),
    Path(PathBuf),
}

impl DirAnchor {
    fn open(&self) -> io::Result<File> {
        match self {
            Self::Handle(dir) => dir.try_clone(),
            Self::Path(path) => {
                let handle = open_selection_root(path)?;
                let meta = handle.metadata()?;
                tree_fs::check_object(&meta)?;
                if !meta.is_dir() {
                    return Err(io::Error::other("expected a directory"));
                }
                Ok(handle)
            }
        }
    }
}

#[derive(Debug)]
struct PinnedRoot {
    name: String,
    anchor: DirAnchor,
    /// `Some` when this root is a regular file under `anchor`; `None` for directories.
    file_version: Option<tree_fs::FileVersion>,
}

#[derive(Debug)]
pub(crate) struct SelectionRoots(Vec<PinnedRoot>);

impl SelectionRoots {
    pub fn pin(paths: Vec<PathBuf>) -> Result<Self, ClipboardError> {
        if paths.is_empty() || paths.len() > MAX_FILE_SELECTION_ENTRIES {
            return Err(ClipboardError::SourceUnavailable);
        }
        let mut parent_handles: HashMap<PathBuf, Arc<File>> = HashMap::new();
        let mut pinned_handles = 0usize;
        let mut roots = Vec::with_capacity(paths.len());
        for path in paths {
            if !path.is_absolute()
                || path
                    .components()
                    .any(|item| matches!(item, Component::ParentDir | Component::CurDir))
            {
                return Err(ClipboardError::SourceUnavailable);
            }
            let name = path
                .file_name()
                .and_then(|value| value.to_str())
                .ok_or(ClipboardError::SourceUnavailable)?
                .to_owned();
            tree_fs::component(&name).map_err(|_| ClipboardError::SourceUnavailable)?;
            let parent = path.parent().ok_or(ClipboardError::SourceUnavailable)?;

            let (parent_ref, newly_opened_parent) = if let Some(cached) = parent_handles.get(parent)
            {
                (Some(Arc::clone(cached)), None)
            } else {
                let opened =
                    open_selection_root(parent).map_err(|_| ClipboardError::SourceUnavailable)?;
                let meta = opened
                    .metadata()
                    .map_err(|_| ClipboardError::SourceUnavailable)?;
                tree_fs::check_object(&meta).map_err(|_| ClipboardError::SourceUnavailable)?;
                if !meta.is_dir() {
                    return Err(ClipboardError::SourceUnavailable);
                }
                (None, Some(opened))
            };
            let parent_file = parent_ref
                .as_deref()
                .or(newly_opened_parent.as_ref())
                .ok_or(ClipboardError::SourceUnavailable)?;
            let child = tree_fs::open_child(parent_file, &name)
                .map_err(|_| ClipboardError::SourceUnavailable)?;
            let meta = child
                .metadata()
                .map_err(|_| ClipboardError::SourceUnavailable)?;
            tree_fs::check_object(&meta).map_err(|_| ClipboardError::SourceUnavailable)?;

            if meta.is_dir() {
                let anchor = if pinned_handles < MAX_PINNED_ROOT_HANDLES {
                    pinned_handles += 1;
                    DirAnchor::Handle(Arc::new(child))
                } else {
                    drop(child);
                    DirAnchor::Path(path)
                };
                roots.push(PinnedRoot {
                    name,
                    anchor,
                    file_version: None,
                });
            } else if meta.is_file() {
                let version = tree_fs::FileVersion::from_handle(&child, &meta)
                    .map_err(|_| ClipboardError::SourceUnavailable)?;
                drop(child);
                let anchor = if let Some(cached) = parent_ref {
                    DirAnchor::Handle(cached)
                } else if pinned_handles < MAX_PINNED_ROOT_HANDLES {
                    let opened = newly_opened_parent.ok_or(ClipboardError::SourceUnavailable)?;
                    let shared = Arc::new(opened);
                    pinned_handles += 1;
                    parent_handles.insert(parent.to_path_buf(), Arc::clone(&shared));
                    DirAnchor::Handle(shared)
                } else {
                    DirAnchor::Path(parent.to_path_buf())
                };
                roots.push(PinnedRoot {
                    name,
                    anchor,
                    file_version: Some(version),
                });
            } else {
                return Err(ClipboardError::SourceUnavailable);
            }
        }
        Ok(Self(roots))
    }

    #[cfg(test)]
    fn open_handle_count(&self) -> usize {
        let mut ptrs = std::collections::HashSet::new();
        for root in &self.0 {
            if let DirAnchor::Handle(handle) = &root.anchor {
                ptrs.insert(Arc::as_ptr(handle));
            }
        }
        ptrs.len()
    }
}

fn open_relative_dir(anchor: &DirAnchor, rel: &[String]) -> io::Result<File> {
    let mut handle = anchor.open()?;
    for component in rel {
        handle = tree_fs::open_child(&handle, component)?;
        let meta = handle.metadata()?;
        tree_fs::check_object(&meta)?;
        if !meta.is_dir() {
            return Err(io::Error::other("expected a directory"));
        }
    }
    Ok(handle)
}

fn open_relative_file(anchor: &DirAnchor, rel: &[String]) -> io::Result<(File, std::fs::Metadata)> {
    let Some((leaf, parents)) = rel.split_last() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "file path requires a basename component",
        ));
    };
    let dir = open_relative_dir(anchor, parents)?;
    let handle = tree_fs::open_child(&dir, leaf)?;
    let meta = handle.metadata()?;
    tree_fs::check_object(&meta)?;
    if !meta.is_file() {
        return Err(io::Error::other("expected a regular file"));
    }
    Ok((handle, meta))
}

fn open_selection_root(path: &Path) -> std::io::Result<File> {
    let bad_path = || std::io::Error::other("expected an absolute filesystem path");
    let mut components = path.components().peekable();
    let mut base = PathBuf::new();
    #[cfg(windows)]
    if let Some(Component::Prefix(prefix)) = components.peek() {
        use std::path::Prefix;
        if !matches!(
            prefix.kind(),
            Prefix::Disk(_) | Prefix::VerbatimDisk(_) | Prefix::UNC(..) | Prefix::VerbatimUNC(..)
        ) {
            return Err(bad_path());
        }
        base.push(prefix.as_os_str());
        components.next();
    }
    let Some(Component::RootDir) = components.next() else {
        return Err(bad_path());
    };
    base.push(std::path::MAIN_SEPARATOR_STR);
    let mut handle = tree_fs::open_root(&base, false)?;
    for item in components {
        let Component::Normal(name) = item else {
            return Err(bad_path());
        };
        handle = tree_fs::open_child(&handle, name.to_str().ok_or_else(bad_path)?)?;
        tree_fs::check_object(&handle.metadata()?)?;
    }
    Ok(handle)
}

#[derive(Clone, Debug)]
struct ScannedFile {
    anchor: DirAnchor,
    rel: Vec<String>,
    version: tree_fs::FileVersion,
}

#[derive(Debug)]
pub(crate) struct ScannedSelection {
    manifest: FileSelectionManifest,
    files: Vec<Option<ScannedFile>>,
}

#[derive(Clone, Debug)]
pub(crate) struct PinnedFile {
    handle: Arc<File>,
    version: tree_fs::FileVersion,
}

impl PinnedFile {
    pub fn size(&self) -> u64 {
        self.version.size
    }

    pub fn open_stream(self) -> Result<Self, ClipboardError> {
        #[cfg(windows)]
        let file = {
            let handle = tree_fs::open_clipboard_reader(&self.handle)
                .map_err(|error| source_unavailable("open_stream", self.size(), error))?;
            Self {
                handle: Arc::new(handle),
                version: self.version,
            }
        };
        #[cfg(not(windows))]
        let file = self;
        file.validate_version()?;
        Ok(file)
    }

    pub fn validate_version(&self) -> Result<(), ClipboardError> {
        let handle = self.handle.as_ref();
        let metadata = handle
            .metadata()
            .map_err(|error| source_unavailable("validate_version", self.size(), error))?;
        let version = tree_fs::FileVersion::from_handle(handle, &metadata)
            .map_err(|error| source_unavailable("validate_version", self.size(), error))?;
        if version != self.version {
            warn_file_failure!(
                "validate_version",
                variant = "version_changed",
                clipboard_error = "SourceUnavailable",
                size = self.size()
            );
            return Err(ClipboardError::SourceUnavailable);
        }
        Ok(())
    }

    pub fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<usize, ClipboardError> {
        // Never depend on a shared cursor, even for interleaved streams.
        #[cfg(unix)]
        let result = std::os::unix::fs::FileExt::read_at(&*self.handle, buffer, offset);
        #[cfg(windows)]
        let result = std::os::windows::fs::FileExt::seek_read(&*self.handle, buffer, offset);
        result.map_err(|error| source_unavailable("read_at", self.size(), error))
    }
}

fn source_unavailable(operation: &'static str, size: u64, error: io::Error) -> ClipboardError {
    let kind = format!("{:?}", error.kind());
    #[cfg(windows)]
    if let Some(code) = error.raw_os_error() {
        let hresult = windows::core::HRESULT::from_win32(code as u32).0 as u32;
        warn_file_failure!(
            operation,
            clipboard_error = "SourceUnavailable",
            io_kind = kind.as_str(),
            hresult = hresult,
            size = size
        );
        return ClipboardError::SourceUnavailable;
    }
    warn_file_failure!(
        operation,
        clipboard_error = "SourceUnavailable",
        io_kind = kind.as_str(),
        size = size
    );
    ClipboardError::SourceUnavailable
}

impl ScannedSelection {
    pub fn manifest(&self) -> &FileSelectionManifest {
        &self.manifest
    }

    pub fn file(&self, index: u32) -> Result<PinnedFile, ClipboardError> {
        let entry = self
            .files
            .get(index as usize)
            .and_then(Option::as_ref)
            .ok_or(ClipboardError::Gone)?;
        let (handle, meta) = open_relative_file(&entry.anchor, &entry.rel)
            .map_err(|error| source_unavailable("open_file", entry.version.size, error))?;
        let current = tree_fs::FileVersion::from_handle(&handle, &meta)
            .map_err(|error| source_unavailable("open_file", entry.version.size, error))?;
        if current != entry.version {
            warn_file_failure!(
                "open_file",
                variant = "version_changed",
                clipboard_error = "SourceUnavailable",
                size = entry.version.size
            );
            return Err(ClipboardError::SourceUnavailable);
        }
        Ok(PinnedFile {
            handle: Arc::new(handle),
            version: entry.version,
        })
    }
}

/// Scans clipboard file/directory roots into a validated `FileSelectionManifest`
/// without reading any file body bytes or retaining per-file open handles.
/// Empty directories are preserved as explicit directory entries, and
/// symlinks/reparse points are rejected.
pub(crate) fn scan_selection(roots: &SelectionRoots) -> Result<ScannedSelection, ClipboardError> {
    let mut entries = Vec::new();
    let mut files = Vec::new();
    for root in &roots.0 {
        if root.name.encode_utf16().count() > MAX_FILE_SELECTION_PATH_UTF16
            || entries.len() >= MAX_FILE_SELECTION_ENTRIES
        {
            return Err(ClipboardError::RepresentationTooLarge);
        }
        if let Some(expected_version) = root.file_version {
            let (handle, meta) = open_relative_file(&root.anchor, std::slice::from_ref(&root.name))
                .map_err(|_| ClipboardError::SourceUnavailable)?;
            let version = tree_fs::FileVersion::from_handle(&handle, &meta)
                .map_err(|_| ClipboardError::SourceUnavailable)?;
            drop(handle);
            if version != expected_version {
                return Err(ClipboardError::SourceUnavailable);
            }
            entries.push(FileSelectionEntry {
                path: root.name.clone(),
                directory: false,
                size: version.size,
            });
            files.push(Some(ScannedFile {
                anchor: root.anchor.clone(),
                rel: vec![root.name.clone()],
                version,
            }));
            continue;
        }

        // Verify the directory root is still accessible and valid before queueing.
        let root_dir =
            open_relative_dir(&root.anchor, &[]).map_err(|_| ClipboardError::SourceUnavailable)?;
        drop(root_dir);
        entries.push(FileSelectionEntry {
            path: root.name.clone(),
            directory: true,
            size: 0,
        });
        files.push(None);

        let mut queue: VecDeque<(String, Vec<String>)> = VecDeque::new();
        queue.push_back((root.name.clone(), Vec::new()));
        while let Some((parent_path, rel_dir)) = queue.pop_front() {
            let dir = open_relative_dir(&root.anchor, &rel_dir)
                .map_err(|_| ClipboardError::SourceUnavailable)?;
            let child_names =
                tree_fs::names(&dir).map_err(|_| ClipboardError::SourceUnavailable)?;
            for child_name in child_names {
                let path = format!("{parent_path}\\{child_name}");
                if path.encode_utf16().count() > MAX_FILE_SELECTION_PATH_UTF16
                    || entries.len() >= MAX_FILE_SELECTION_ENTRIES
                {
                    return Err(ClipboardError::RepresentationTooLarge);
                }
                let child = tree_fs::open_child(&dir, &child_name)
                    .map_err(|_| ClipboardError::SourceUnavailable)?;
                let meta = child
                    .metadata()
                    .map_err(|_| ClipboardError::SourceUnavailable)?;
                tree_fs::check_object(&meta).map_err(|_| ClipboardError::SourceUnavailable)?;
                let mut child_rel = Vec::with_capacity(rel_dir.len() + 1);
                child_rel.extend_from_slice(&rel_dir);
                child_rel.push(child_name);
                if meta.is_dir() {
                    drop(child);
                    entries.push(FileSelectionEntry {
                        path: path.clone(),
                        directory: true,
                        size: 0,
                    });
                    files.push(None);
                    queue.push_back((path, child_rel));
                } else if meta.is_file() {
                    let version = tree_fs::FileVersion::from_handle(&child, &meta)
                        .map_err(|_| ClipboardError::SourceUnavailable)?;
                    drop(child);
                    entries.push(FileSelectionEntry {
                        path,
                        directory: false,
                        size: version.size,
                    });
                    files.push(Some(ScannedFile {
                        anchor: root.anchor.clone(),
                        rel: child_rel,
                        version,
                    }));
                } else {
                    return Err(ClipboardError::SourceUnavailable);
                }
            }
            drop(dir);
        }
    }
    let manifest = FileSelectionManifest { entries };
    manifest.validate()?;
    Ok(ScannedSelection { manifest, files })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_single_multi_nested_and_empty_dirs_and_streams_files() {
        let root = tempfile::tempdir().unwrap();
        let top_file = root.path().join("alpha.txt");
        std::fs::write(&top_file, b"hello alpha").unwrap();

        let folder = root.path().join("project");
        let empty_dir = folder.join("empty_sub");
        let nested_dir = folder.join("nested").join("deep");
        std::fs::create_dir_all(&empty_dir).unwrap();
        std::fs::create_dir_all(&nested_dir).unwrap();
        let nested_file = nested_dir.join("note.bin");
        std::fs::write(&nested_file, [7u8; 32]).unwrap();

        let scanned =
            scan_selection(&SelectionRoots::pin(vec![top_file, folder]).unwrap()).unwrap();
        let paths: Vec<(&str, bool, u64)> = scanned
            .manifest()
            .entries
            .iter()
            .map(|e| (e.path.as_str(), e.directory, e.size))
            .collect();
        assert_eq!(
            paths,
            vec![
                ("alpha.txt", false, 11),
                ("project", true, 0),
                ("project\\empty_sub", true, 0),
                ("project\\nested", true, 0),
                ("project\\nested\\deep", true, 0),
                ("project\\nested\\deep\\note.bin", false, 32),
            ]
        );
        assert!(scanned.file(1).is_err());
        assert!(scanned.file(2).is_err());
        let file = scanned.file(5).unwrap();
        let mut contents = [0; 32];
        assert_eq!(file.size(), 32);
        assert_eq!(file.read_at(0, &mut contents).unwrap(), 32);
        assert_eq!(contents, [7; 32]);
    }

    #[test]
    fn rejects_same_length_mutation_of_the_scanned_file() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("version.txt");
        std::fs::write(&path, b"before").unwrap();
        let scan = scan_selection(&SelectionRoots::pin(vec![path.clone()]).unwrap()).unwrap();
        let file = scan.file(0).unwrap().open_stream().unwrap();
        let mut head = [0; 3];
        assert_eq!(file.read_at(0, &mut head).unwrap(), head.len());
        assert_eq!(&head, b"bef");
        let mut tail = [0; 3];
        assert_eq!(file.clone().read_at(3, &mut tail).unwrap(), tail.len());
        assert_eq!(&tail, b"ore");
        assert_eq!(file.read_at(1, &mut head).unwrap(), head.len());
        assert_eq!(&head, b"efo");

        #[cfg(windows)]
        {
            assert!(std::fs::OpenOptions::new().write(true).open(&path).is_err());
            drop(file);
        }
        std::fs::write(&path, b"AFTER!").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(60)),
            )
            .unwrap();
        #[cfg(not(windows))]
        assert_eq!(
            file.validate_version(),
            Err(ClipboardError::SourceUnavailable)
        );
        assert_eq!(
            scan.file(0).and_then(PinnedFile::open_stream).unwrap_err(),
            ClipboardError::SourceUnavailable
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_at_scan_and_after_post_copy_swap() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("real.txt");
        std::fs::write(&target, b"secret").unwrap();
        let link = root.path().join("link.txt");
        symlink(&target, &link).unwrap();

        assert_eq!(
            SelectionRoots::pin(vec![link]).unwrap_err(),
            ClipboardError::SourceUnavailable
        );

        let folder = root.path().join("dir");
        std::fs::create_dir(&folder).unwrap();
        let doc = folder.join("doc.txt");
        std::fs::write(&doc, b"initial").unwrap();
        let roots = SelectionRoots::pin(vec![folder.clone()]).unwrap();
        let moved = root.path().join("moved");
        std::fs::rename(&folder, &moved).unwrap();
        symlink(root.path(), &folder).unwrap();
        let scanned = scan_selection(&roots).unwrap();
        let doc = moved.join("doc.txt");

        // A later rename/reparse cannot retarget either an advertised path or index.
        std::fs::remove_file(&doc).unwrap();
        symlink(&target, &doc).unwrap();
        assert_eq!(
            scanned.file(1).unwrap_err(),
            ClipboardError::SourceUnavailable
        );
    }

    #[test]
    fn scan_selection_bounds_open_handles_for_large_selection() {
        let root = tempfile::tempdir().unwrap();
        let flat_dir = root.path().join("flat");
        std::fs::create_dir(&flat_dir).unwrap();
        let mut flat_files = Vec::new();
        for index in 0..120 {
            let file = flat_dir.join(format!("item_{index:03}.txt"));
            std::fs::write(&file, format!("payload-{index}")).unwrap();
            flat_files.push(file);
        }
        let flat_roots = SelectionRoots::pin(flat_files).unwrap();
        assert_eq!(flat_roots.open_handle_count(), 1);
        let flat_scanned = scan_selection(&flat_roots).unwrap();
        assert_eq!(flat_scanned.manifest().entries.len(), 120);
        let mut buf = [0u8; 16];
        let n = flat_scanned
            .file(119)
            .unwrap()
            .read_at(0, &mut buf)
            .unwrap();
        assert_eq!(&buf[..n], b"payload-119");

        // Selections spanning more than MAX_PINNED_ROOT_HANDLES distinct directories
        // stay strictly within the pinned handle cap and still reopen safely on demand.
        let mut distinct_roots = Vec::new();
        for index in 0..(MAX_PINNED_ROOT_HANDLES + 20) {
            let sub = root.path().join(format!("dir_{index:03}"));
            std::fs::create_dir(&sub).unwrap();
            let file = sub.join(format!("file_{index:03}.txt"));
            std::fs::write(&file, format!("dir-{index}")).unwrap();
            distinct_roots.push(file);
        }
        let multi_roots = SelectionRoots::pin(distinct_roots).unwrap();
        assert_eq!(multi_roots.open_handle_count(), MAX_PINNED_ROOT_HANDLES);
        let multi_scanned = scan_selection(&multi_roots).unwrap();
        assert_eq!(
            multi_scanned.manifest().entries.len(),
            MAX_PINNED_ROOT_HANDLES + 20
        );
        let last_index = (MAX_PINNED_ROOT_HANDLES + 19) as u32;
        let n = multi_scanned
            .file(last_index)
            .unwrap()
            .read_at(0, &mut buf)
            .unwrap();
        assert_eq!(
            &buf[..n],
            format!("dir-{}", MAX_PINNED_ROOT_HANDLES + 19).as_bytes()
        );
    }

    #[test]
    fn rejects_parent_dir_escape_paths() {
        let root = tempfile::tempdir().unwrap();
        let sub = root.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        let file = root.path().join("escape.txt");
        std::fs::write(&file, b"nope").unwrap();
        let escaped = sub.join("..").join("escape.txt");
        assert_eq!(
            SelectionRoots::pin(vec![escaped]).unwrap_err(),
            ClipboardError::SourceUnavailable
        );
    }
}

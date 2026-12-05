//! Safe on-demand scanning and handle-relative opening for clipboard file selections.
use crate::{
    clipboard::{
        ClipboardError, FileSelectionEntry, FileSelectionManifest, MAX_FILE_SELECTION_ENTRIES,
        MAX_FILE_SELECTION_PATH_UTF16, warn_file_failure,
    },
    native_file_transfer::tree_fs,
};
use std::{
    collections::VecDeque,
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
};

#[derive(Debug)]
pub(crate) struct SelectionRoots(Vec<(String, File)>);

impl SelectionRoots {
    pub fn pin(paths: Vec<PathBuf>) -> Result<Self, ClipboardError> {
        if paths.is_empty() || paths.len() > MAX_FILE_SELECTION_ENTRIES {
            return Err(ClipboardError::SourceUnavailable);
        }
        paths
            .into_iter()
            .map(|path| {
                if !path.is_absolute() {
                    return Err(ClipboardError::SourceUnavailable);
                }
                let name = path
                    .file_name()
                    .and_then(|value| value.to_str())
                    .ok_or(ClipboardError::SourceUnavailable)?;
                let handle =
                    open_selection_root(&path).map_err(|_| ClipboardError::SourceUnavailable)?;
                Ok((name.to_owned(), handle))
            })
            .collect::<Result<_, _>>()
            .map(Self)
    }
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

#[derive(Debug)]
pub(crate) struct ScannedSelection {
    manifest: FileSelectionManifest,
    files: Vec<Option<PinnedFile>>,
}

#[derive(Clone, Debug)]
pub(crate) struct PinnedFile {
    handle: Arc<Mutex<File>>,
    version: tree_fs::FileVersion,
}

impl PinnedFile {
    pub fn size(&self) -> u64 {
        self.version.size
    }

    pub fn open_stream(self) -> Result<Self, ClipboardError> {
        #[cfg(windows)]
        let file = {
            let handle = tree_fs::open_clipboard_reader(&self.handle.lock().unwrap())
                .map_err(|error| source_unavailable("open_stream", self.size(), error))?;
            Self {
                handle: Arc::new(Mutex::new(handle)),
                version: self.version,
            }
        };
        #[cfg(not(windows))]
        let file = self;
        file.validate_version()?;
        Ok(file)
    }

    pub fn validate_version(&self) -> Result<(), ClipboardError> {
        let handle = self.handle.lock().unwrap();
        let metadata = handle
            .metadata()
            .map_err(|error| source_unavailable("validate_version", self.size(), error))?;
        let version = tree_fs::FileVersion::from_handle(&handle, &metadata)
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
        // Cloned handles can share a cursor; each offset read is one operation.
        let mut handle = self.handle.lock().unwrap();
        handle
            .seek(SeekFrom::Start(offset))
            .and_then(|_| handle.read(buffer))
            .map_err(|error| source_unavailable("read_at", self.size(), error))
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
        self.files
            .get(index as usize)
            .and_then(Option::as_ref)
            .cloned()
            .ok_or(ClipboardError::Gone)
    }
}

/// Scans clipboard file/directory roots into a validated `FileSelectionManifest`
/// without reading any file body bytes. Empty directories are preserved as
/// explicit directory entries, and symlinks/reparse points are rejected.
pub(crate) fn scan_selection(roots: &SelectionRoots) -> Result<ScannedSelection, ClipboardError> {
    let mut entries = Vec::new();
    let mut files = Vec::new();
    let mut record = |path: String, handle: File| {
        if path.encode_utf16().count() > MAX_FILE_SELECTION_PATH_UTF16
            || entries.len() >= MAX_FILE_SELECTION_ENTRIES
        {
            return Err(ClipboardError::RepresentationTooLarge);
        }
        let meta = handle
            .metadata()
            .map_err(|_| ClipboardError::SourceUnavailable)?;
        tree_fs::check_object(&meta).map_err(|_| ClipboardError::SourceUnavailable)?;
        let directory = meta.is_dir();
        let size = if directory { 0 } else { meta.len() };
        entries.push(FileSelectionEntry {
            path,
            directory,
            size,
        });
        if directory {
            files.push(None);
            Ok(Some(handle))
        } else {
            let version = tree_fs::FileVersion::from_handle(&handle, &meta)
                .map_err(|_| ClipboardError::SourceUnavailable)?;
            files.push(Some(PinnedFile {
                handle: Arc::new(Mutex::new(handle)),
                version,
            }));
            Ok(None)
        }
    };
    for (name, root) in &roots.0 {
        let handle = root
            .try_clone()
            .map_err(|_| ClipboardError::SourceUnavailable)?;
        let mut queue = VecDeque::new();
        if let Some(dir) = record(name.clone(), handle)? {
            queue.push_back((name.clone(), dir));
        }
        while let Some((parent, dir)) = queue.pop_front() {
            for name in tree_fs::names(&dir).map_err(|_| ClipboardError::SourceUnavailable)? {
                let child = tree_fs::open_child(&dir, &name)
                    .map_err(|_| ClipboardError::SourceUnavailable)?;
                let path = format!("{parent}\\{name}");
                if let Some(child_dir) = record(path.clone(), child)? {
                    queue.push_back((path, child_dir));
                }
            }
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
            scan.file(0).unwrap().open_stream().unwrap_err(),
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
        let mut contents = [0; 7];
        assert_eq!(
            scanned.file(1).unwrap().read_at(0, &mut contents).unwrap(),
            7
        );
        assert_eq!(&contents, b"initial");
    }
}

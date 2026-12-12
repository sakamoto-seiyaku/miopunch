//! Directory operations relative to held handles. Only validated single components reach the OS.
use crate::file_transfer::{MAX_TREE_DEPTH, MAX_TREE_ENTRIES};
use std::{
    fmt,
    fs::{File, Metadata},
    io,
    path::Path,
};

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub(crate) use unix::*;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::*;

#[derive(Debug)]
pub(super) enum TreeLimit {
    Entries,
    Depth,
}

fn grouped_decimal(value: u64) -> String {
    let digits = value.to_string();
    let mut grouped = String::new();
    for (i, digit) in digits.bytes().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(char::from(digit));
    }
    grouped
}

impl fmt::Display for TreeLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Entries => write!(
                f,
                "目录超过 {} 个文件和子目录，请分几个子目录分享",
                grouped_decimal(MAX_TREE_ENTRIES)
            ),
            Self::Depth => write!(
                f,
                "子目录超过 {} 层，请从更深一级的目录开始分享",
                grouped_decimal(u64::from(MAX_TREE_DEPTH))
            ),
        }
    }
}

impl std::error::Error for TreeLimit {}

pub(super) fn child_directory_depth(parent: u16) -> io::Result<u16> {
    if parent >= MAX_TREE_DEPTH {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            TreeLimit::Depth,
        ));
    }
    Ok(parent + 1)
}

fn entry_budget(mut remaining: u64) -> impl FnMut() -> io::Result<()> {
    move || {
        remaining = remaining
            .checked_sub(1)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, TreeLimit::Entries))?;
        Ok(())
    }
}

pub(super) fn names_bounded(dir: &File, max_entries: u64) -> io::Result<Vec<String>> {
    read_names(dir, entry_budget(max_entries))
}

pub(crate) fn names(dir: &File) -> io::Result<Vec<String>> {
    read_names(dir, || Ok(()))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct FileVersion {
    pub size: u64,
    modified: std::time::SystemTime,
    identity: super::FileIdentity,
}

impl FileVersion {
    pub fn from_handle(file: &File, metadata: &Metadata) -> io::Result<Self> {
        Ok(Self {
            size: metadata.len(),
            modified: metadata.modified()?,
            identity: super::file_identity(file)?,
        })
    }
}

pub(crate) fn component(name: &str) -> io::Result<&str> {
    if super::native_basename(name) {
        Ok(name)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid filename component",
        ))
    }
}

pub(crate) fn check_object(metadata: &Metadata) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes()
            & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
            != 0
        {
            return Err(io::Error::other("reparse points cannot be shared"));
        }
    }
    if metadata.is_file() || metadata.is_dir() {
        Ok(())
    } else {
        Err(io::Error::other("expected a regular file or directory"))
    }
}

pub(crate) fn open_root(path: &Path, writable: bool) -> io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::*;
        options
            .write(writable)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let _ = writable;
        options.custom_flags(
            (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
        );
    }
    let file = options.open(path)?;
    check_object(&file.metadata()?)?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_enumeration_stops_at_the_first_excess_name() {
        let tmp = tempfile::tempdir().unwrap();
        let expected: Vec<_> = (0..20).map(|i| format!("file-{i:02}")).collect();
        for name in expected.iter().rev() {
            File::create(tmp.path().join(name)).unwrap();
        }
        let dir = open_root(tmp.path(), false).unwrap();
        let mut claim = entry_budget(5);
        let mut visited = 0;
        let err = read_names(&dir, || {
            visited += 1;
            claim()
        })
        .unwrap_err();
        assert_eq!(visited, 6);
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            names_bounded(&dir, 5).unwrap_err().to_string(),
            err.to_string()
        );
        assert_eq!(names_bounded(&dir, 20).unwrap(), expected);
        assert_eq!(names(&dir).unwrap(), expected);
    }

    #[test]
    fn tree_budget_accepts_65536_entries_and_rejects_the_next() {
        let mut claim = entry_budget(MAX_TREE_ENTRIES);
        for _ in 0..65_536 {
            claim().unwrap();
        }
        let err = claim().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            err.to_string(),
            "目录超过 65,536 个文件和子目录，请分几个子目录分享"
        );
    }
}

//! Platform-specific publication of already-flushed native private files.
//! Windows has no Unix directory-fsync equivalent here: use write-through
//! MoveFileExW for publication, and FlushFileBuffers (File::sync_all) for data.
use std::{
    fs::{File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};

/// A local default for new receive tasks. It does not enable receiving.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum FileReceiveFolder {
    #[default]
    SystemDownloads,
    ChosenDirectory(PathBuf),
}

impl FileReceiveFolder {
    pub(crate) fn directory(&self) -> io::Result<PathBuf> {
        match self {
            Self::SystemDownloads => system_downloads_directory(),
            Self::ChosenDirectory(directory) => Ok(directory.clone()),
        }
    }

    pub(crate) fn writable_directory(&self) -> io::Result<PathBuf> {
        let path = self.directory()?;
        if !path.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "an absolute folder path is required",
            ));
        }
        let path = path.canonicalize()?;
        if !path.metadata()?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                "the selected path is not a folder",
            ));
        }
        let probe = path.join(format!(".mio-{:032x}", rand::random::<u128>()));
        drop(create_private_file(&probe)?);
        std::fs::remove_file(probe)?;
        Ok(path)
    }
}

fn create_private_file(path: &Path) -> io::Result<File> {
    #[cfg(windows)]
    if crate::windows_service::config::is_protected_machine_path(path)? {
        // Establish the service owner and protected DACL at creation, also
        // for same-directory temporaries that will be renamed into place.
        return crate::windows_service::config::create_protected_file(path);
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn write_private_contents(mut file: File, bytes: &[u8]) -> io::Result<()> {
    file.write_all(bytes)?;
    file.sync_all()
}

pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_private_contents(create_private_file(path)?, bytes)
}

/// Same-directory no-overwrite creation of a fully flushed private file.
/// Write or sync failures leave no partial target behind so retries succeed.
pub(crate) fn write_private_new_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = private_file_parent(path);
    let temporary = parent.join(format!(".mio-{:032x}", rand::random::<u128>()));
    let file = create_private_file(&temporary)?;
    let result = (|| {
        // Drop the file before publishing on Windows.
        write_private_contents(file, bytes)?;
        publish_file(&temporary, path)
    })();
    let _ = std::fs::remove_file(&temporary);
    result?;
    sync_directory(parent)
}

/// Same-directory replacement of a fully flushed private file. Only a file
/// successfully created by this operation is eligible for temporary cleanup.
pub(crate) fn write_private_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    #[cfg(not(windows))]
    let directory = File::open(private_file_parent(path))?;
    replace_private_contents(path, bytes)?;
    #[cfg(not(windows))]
    directory.sync_all()?;
    Ok(())
}

fn private_file_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// Publish a local preference for normal close and reopen. Replacement is the
/// last fallible step so callers can switch the live value after publication.
pub(crate) fn replace_private_contents(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let temporary = private_file_parent(path).join(format!(".mio-{:032x}", rand::random::<u128>()));
    let file = create_private_file(&temporary)?;
    let result = (|| {
        // Drop the file before MoveFileExW on Windows.
        write_private_contents(file, bytes)?;
        replace_file(&temporary, path)
    })();
    let _ = std::fs::remove_file(temporary);
    result
}

#[cfg(not(windows))]
pub(crate) fn sync_directory(path: &Path) -> io::Result<()> {
    std::fs::File::open(path)?.sync_all()
}

#[cfg(windows)]
pub(crate) fn sync_directory(_path: &Path) -> io::Result<()> {
    // Publication uses MOVEFILE_WRITE_THROUGH below. Opening a directory as a
    // regular File fails with ERROR_ACCESS_DENIED on Windows. We do not claim
    // physical-power-loss guarantees for a filesystem not runtime-qualified.
    Ok(())
}

pub(crate) fn publish_file(source: &Path, target: &Path) -> io::Result<()> {
    #[cfg(windows)]
    return move_windows(source, target, false);
    // Android SELinux can deny hard links even in a writable shell directory.
    // renameat2 preserves atomic, no-overwrite publication without link permission.
    #[cfg(target_os = "android")]
    return rustix::fs::renameat_with(
        rustix::fs::CWD,
        source,
        rustix::fs::CWD,
        target,
        rustix::fs::RenameFlags::NOREPLACE,
    )
    .map_err(Into::into);
    #[cfg(not(any(windows, target_os = "android")))]
    std::fs::hard_link(source, target)
}

pub(crate) fn replace_file(source: &Path, target: &Path) -> io::Result<()> {
    #[cfg(windows)]
    return move_windows(source, target, true);
    #[cfg(not(windows))]
    std::fs::rename(source, target)
}

/// Encodes an absolute verbatim filesystem path, including its terminating NUL.
#[cfg(windows)]
pub fn win32_wide_path(path: &Path) -> io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Component, Prefix};

    // Resolve relative paths and Win32 dot/slash syntax before adding a
    // verbatim prefix, which disables that normalization in the callee.
    let path = std::path::absolute(path)?;
    let mut name = Vec::new();
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a Windows file path",
        ));
    };
    match prefix.kind() {
        Prefix::Disk(_) => {
            name.extend(r"\\?\".encode_utf16());
            name.extend(path.as_os_str().encode_wide());
        }
        Prefix::UNC(..) => {
            name.extend(r"\\?\UNC\".encode_utf16());
            name.extend(path.as_os_str().encode_wide().skip(2));
        }
        kind if kind.is_verbatim() => name.extend(path.as_os_str().encode_wide()),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a Windows file path",
            ));
        }
    }
    if name.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path contains NUL",
        ));
    }
    name.push(0);
    Ok(name)
}

#[cfg(windows)]
pub(crate) fn move_windows(source: &Path, target: &Path, replace: bool) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };
    let source = win32_wide_path(source)?;
    let target = win32_wide_path(target)?;
    let flags = MOVEFILE_WRITE_THROUGH
        | if replace {
            MOVEFILE_REPLACE_EXISTING
        } else {
            0
        };
    // Both pointers own NUL-terminated UTF-16 until the synchronous call ends.
    // No COPY_ALLOWED: publication must remain a same-volume rename.
    if unsafe { MoveFileExW(source.as_ptr(), target.as_ptr(), flags) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Resolve the user's configured Windows Downloads known folder, including
/// redirected folders. The receiving service binds the resolved directory.
#[cfg(windows)]
pub(crate) fn system_downloads_directory() -> io::Result<PathBuf> {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt, ptr::null_mut};
    use windows_sys::Win32::{
        System::Com::CoTaskMemFree,
        UI::Shell::{FOLDERID_Downloads, KF_FLAG_DEFAULT, SHGetKnownFolderPath},
    };

    let mut value = null_mut();
    // The API assigns a NUL-terminated string allocated with CoTaskMemAlloc.
    let result = unsafe {
        SHGetKnownFolderPath(
            &FOLDERID_Downloads,
            KF_FLAG_DEFAULT as u32,
            null_mut(),
            &mut value,
        )
    };
    let path = if result >= 0 && !value.is_null() {
        let length = (0..)
            .take_while(|&index| unsafe { *value.add(index) != 0 })
            .count();
        Some(OsString::from_wide(unsafe { std::slice::from_raw_parts(value, length) }).into())
    } else {
        None
    };
    // The caller frees any returned allocation, including on HRESULT failure.
    unsafe { CoTaskMemFree(value.cast()) };
    path.ok_or_else(|| {
        io::Error::other(format!(
            "Windows Downloads is unavailable (HRESULT {result:#x})"
        ))
    })
}

#[cfg(target_os = "linux")]
fn system_downloads_directory() -> io::Result<PathBuf> {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};

    let home = std::env::home_dir().filter(|path| path.is_absolute());
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| home.as_ref().map(|path| path.join(".config")))
        .ok_or_else(downloads_unavailable)?;
    let contents = std::fs::read(config.join("user-dirs.dirs"))?;
    for line in contents.split(|&byte| byte == b'\n').rev() {
        let Some(value) = line.trim_ascii().strip_prefix(b"XDG_DOWNLOAD_DIR=") else {
            continue;
        };
        let Some(value) = value.trim_ascii().strip_prefix(b"\"") else {
            break;
        };
        let (mut path, value) = match value.strip_prefix(b"$HOME/") {
            Some(relative) => (
                home.as_ref().ok_or_else(downloads_unavailable)?.clone(),
                relative,
            ),
            None if value.starts_with(b"/") => (PathBuf::new(), value),
            _ => break,
        };
        // XDG user-dirs writes a double-quoted absolute path or a path under
        // $HOME. Read the path without evaluating the file as a shell script.
        let mut name = Vec::new();
        let mut bytes = value.iter().copied();
        while let Some(byte) = bytes.next() {
            match byte {
                b'"' => {
                    path.push(OsString::from_vec(name));
                    if path.is_absolute() && Some(&path) != home.as_ref() {
                        return Ok(path);
                    }
                    break;
                }
                b'\\' => name.extend(bytes.next()),
                _ => name.push(byte),
            }
        }
        break;
    }
    Err(downloads_unavailable())
}

#[cfg(not(any(windows, target_os = "linux")))]
fn system_downloads_directory() -> io::Result<PathBuf> {
    Err(downloads_unavailable())
}

#[cfg(not(windows))]
fn downloads_unavailable() -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        "the system Downloads folder is unavailable",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[cfg(windows)]
    #[test]
    fn win32_paths_are_absolute_and_verbatim() {
        for (input, expected) in [
            (r"C:\one\..\two", r"\\?\C:\two"),
            (r"\\server\share\two", r"\\?\UNC\server\share\two"),
            (r"\\?\UNC\server\share\two", r"\\?\UNC\server\share\two"),
        ] {
            let name = win32_wide_path(Path::new(input)).unwrap();
            assert_eq!(name, expected.encode_utf16().chain([0]).collect::<Vec<_>>());
        }
        assert!(win32_wide_path(Path::new("x\0y")).is_err());
    }

    #[test]
    fn write_private_new_atomic_publishes_once_and_cleans_up_temp_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("backup.json");
        write_private_new_atomic(&target, b"first-backup").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"first-backup");

        let entries = || -> Vec<String> {
            fs::read_dir(dir.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        };
        assert_eq!(entries(), vec!["backup.json"]);

        let err = write_private_new_atomic(&target, b"second-backup").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&target).unwrap(), b"first-backup");
        assert_eq!(entries(), vec!["backup.json"]);

        let blocked_dir = dir.path().join("existing-dir");
        fs::create_dir(&blocked_dir).unwrap();
        assert!(write_private_new_atomic(&blocked_dir, b"cannot-publish").is_err());
        let mut remaining = entries();
        remaining.sort();
        assert_eq!(remaining, vec!["backup.json", "existing-dir"]);
    }
}

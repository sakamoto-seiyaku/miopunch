//! Platform-specific creation and publication of native files.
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
        resolve_writable_directory(&self.directory()?, false)
    }
}

/// Check a previously bound location without creating it or following a
/// redirect to a different canonical path.
#[cfg(target_os = "linux")]
pub(crate) fn check_pinned_receive_directory(path: &Path) -> io::Result<()> {
    resolve_writable_directory(path, true).map(drop)
}

fn resolve_writable_directory(path: &Path, pinned: bool) -> io::Result<PathBuf> {
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "an absolute folder path is required",
        ));
    }
    let resolved = path.canonicalize()?;
    if pinned && resolved != path {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the saved receive folder now resolves to a different location",
        ));
    }
    if !resolved.metadata()?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            "the selected path is not a folder",
        ));
    }
    let probe = resolved.join(format!(".mio-{:032x}", rand::random::<u128>()));
    drop(create_private_file(&probe)?);
    std::fs::remove_file(probe)?;
    Ok(resolved)
}

/// Explicit opt-in; machine-owned and ordinary native files use their own policies.
#[cfg(windows)]
pub(crate) mod account_private {
    use super::{File, Path, io, win32_wide_path};
    use std::{
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        ptr::null_mut,
    };
    use windows_sys::Win32::{
        Foundation::{GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE},
        Security::{
            ACCESS_ALLOWED_ACE, ACL, ACL_REVISION, AddAccessAllowedAce, GetTokenInformation,
            InitializeAcl, InitializeSecurityDescriptor, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES,
            SECURITY_DESCRIPTOR, SECURITY_MAX_SID_SIZE, SetSecurityDescriptorControl,
            SetSecurityDescriptorDacl, SetSecurityDescriptorOwner, TOKEN_QUERY, TOKEN_USER,
            TokenUser,
        },
        Storage::FileSystem::{
            CREATE_NEW, CreateFileW, DELETE, FILE_ALL_ACCESS, FILE_ATTRIBUTE_NORMAL,
            FILE_ATTRIBUTE_TEMPORARY, FILE_DISPOSITION_INFO, FILE_FLAG_DELETE_ON_CLOSE,
            FileDispositionInfo, GetVolumeInformationByHandleW, SetFileInformationByHandle,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };

    #[derive(Clone, Copy)]
    pub(crate) enum Lifetime {
        Named,
        DeleteOnClose,
    }

    const TOKEN_USER_WORDS: usize =
        (size_of::<TOKEN_USER>() + SECURITY_MAX_SID_SIZE as usize).div_ceil(size_of::<usize>());

    fn process_user(storage: &mut [usize; TOKEN_USER_WORDS]) -> io::Result<&TOKEN_USER> {
        let mut token = null_mut();
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = unsafe { OwnedHandle::from_raw_handle(token) };
        let mut returned = 0;
        if unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                storage.as_mut_ptr().cast(),
                size_of_val(storage) as u32,
                &mut returned,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // Both TOKEN_USER and its SID live in the caller's aligned buffer.
        Ok(unsafe { &*storage.as_ptr().cast::<TOKEN_USER>() })
    }

    /// Exclusively creates a file owned by the process account, with no inherited ACEs.
    pub(crate) fn create(path: &Path, lifetime: Lifetime) -> io::Result<File> {
        let name = win32_wide_path(path)?;
        let mut user = [0; TOKEN_USER_WORDS];
        let sid = process_user(&mut user)?.User.Sid;
        const ACL_WORDS: usize =
            (size_of::<ACL>() + size_of::<ACCESS_ALLOWED_ACE>() + SECURITY_MAX_SID_SIZE as usize)
                .div_ceil(size_of::<u32>());
        let mut acl = [0u32; ACL_WORDS];
        let dacl = acl.as_mut_ptr().cast::<ACL>();
        let mut descriptor = SECURITY_DESCRIPTOR::default();
        let sd = (&raw mut descriptor).cast();
        // Revision 1 is SECURITY_DESCRIPTOR_REVISION; the descriptor uses one
        // explicit ACE and cannot inherit any access from the parent directory.
        if unsafe {
            InitializeAcl(dacl, size_of_val(&acl) as u32, ACL_REVISION) == 0
                || AddAccessAllowedAce(dacl, ACL_REVISION, FILE_ALL_ACCESS, sid) == 0
                || InitializeSecurityDescriptor(sd, 1) == 0
                || SetSecurityDescriptorOwner(sd, sid, 0) == 0
                || SetSecurityDescriptorDacl(sd, 1, dacl, 0) == 0
                || SetSecurityDescriptorControl(sd, SE_DACL_PROTECTED, SE_DACL_PROTECTED) == 0
        } {
            return Err(io::Error::last_os_error());
        }
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        let flags = match lifetime {
            Lifetime::Named => FILE_ATTRIBUTE_NORMAL,
            Lifetime::DeleteOnClose => FILE_ATTRIBUTE_TEMPORARY | FILE_FLAG_DELETE_ON_CLOSE,
        };
        // DELETE also lets us roll back a named file by *handle* on a volume
        // check failure. Closing and then unlinking the name could delete a replacement.
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE | DELETE,
                0,
                &attributes,
                CREATE_NEW,
                flags,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let file = unsafe { File::from_raw_handle(handle) };
        if let Err(error) = require_persistent_acls(&file) {
            if let Lifetime::Named = lifetime {
                let info = FILE_DISPOSITION_INFO { DeleteFile: true };
                if unsafe {
                    SetFileInformationByHandle(
                        handle,
                        FileDispositionInfo,
                        (&raw const info).cast(),
                        size_of_val(&info) as u32,
                    )
                } == 0
                {
                    let cleanup = io::Error::last_os_error();
                    return Err(io::Error::new(
                        error.kind(),
                        format!("{error}; could not remove {}: {cleanup}", path.display()),
                    ));
                }
            }
            return Err(error);
        }
        Ok(file)
    }

    fn require_persistent_acls(file: &File) -> io::Result<()> {
        const FILE_PERSISTENT_ACLS: u32 = 0x8;
        let mut flags = 0;
        if unsafe {
            GetVolumeInformationByHandleW(
                file.as_raw_handle(),
                null_mut(),
                0,
                null_mut(),
                null_mut(),
                &mut flags,
                null_mut(),
                0,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        if flags & FILE_PERSISTENT_ACLS == 0 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "account-private files require a volume with persistent ACLs",
            ));
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn assert_private(file: &File) {
        use windows_sys::Win32::Security::{
            DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetKernelObjectSecurity,
            GetSecurityDescriptorControl, GetSecurityDescriptorDacl, GetSecurityDescriptorOwner,
            OWNER_SECURITY_INFORMATION,
        };

        let mut user = [0; TOKEN_USER_WORDS];
        let sid = process_user(&mut user).unwrap().User.Sid;
        let mut descriptor = [0usize; 64];
        let sd = descriptor.as_mut_ptr().cast();
        let mut needed = 0;
        unsafe {
            assert_ne!(
                GetKernelObjectSecurity(
                    file.as_raw_handle(),
                    OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                    sd,
                    size_of_val(&descriptor) as u32,
                    &mut needed,
                ),
                0,
                "{}",
                io::Error::last_os_error()
            );
            let (mut control, mut revision) = (0, 0);
            assert_ne!(
                GetSecurityDescriptorControl(sd, &mut control, &mut revision),
                0
            );
            assert_ne!(control & SE_DACL_PROTECTED, 0);
            let (mut dacl, mut owner) = (null_mut(), null_mut());
            let (mut present, mut defaulted) = (0, 0);
            assert_ne!(
                GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted),
                0
            );
            assert!(present != 0 && !dacl.is_null());
            assert_eq!((*dacl).AceCount, 1);
            assert_ne!(
                GetSecurityDescriptorOwner(sd, &mut owner, &mut defaulted),
                0
            );
            assert!(!owner.is_null());
            assert_ne!(EqualSid(owner, sid), 0);
            let mut ace = null_mut();
            assert_ne!(GetAce(dacl, 0, &mut ace), 0);
            let ace = ace.cast::<ACCESS_ALLOWED_ACE>();
            assert_eq!((*ace).Header.AceType, 0); // ACCESS_ALLOWED_ACE_TYPE
            assert_eq!((*ace).Header.AceFlags, 0);
            assert_eq!((*ace).Mask, FILE_ALL_ACCESS);
            assert_ne!(EqualSid(owner, (&raw mut (*ace).SidStart).cast()), 0);
        }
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

/// One ordered disk lane per durability domain. Admission precedes dispatch;
/// dropping the waiter cannot release the lane under an in-flight rename.
/// Callers own the generation check and live-state publication inside the job.
#[derive(Default)]
pub(crate) struct PrivateFileOwner(std::sync::Arc<tokio::sync::Mutex<()>>);

impl PrivateFileOwner {
    pub(crate) async fn run<T: Send + 'static>(
        &self,
        job: impl FnOnce() -> T + Send + 'static,
    ) -> io::Result<T> {
        let guard = self.0.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            job()
        })
        .await
        .map_err(io::Error::other)
    }
}

/// Same-directory no-overwrite creation of a fully flushed private file.
/// A directory sync error can leave the complete target visible.
pub(crate) fn write_private_new_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    PrivateReplacement::stage(path, bytes)?.publish_new()?;
    sync_directory(private_file_parent(path))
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
    PrivateReplacement::stage(path, bytes)?.replace()
}

/// A flushed candidate owns its temporary name, including during cancellation.
/// Replacement and directory sync are deliberately separate decisions.
pub(crate) struct PrivateReplacement {
    temporary: PathBuf,
    renamed: bool,
    target: PathBuf,
}

impl PrivateReplacement {
    pub(crate) fn stage(path: &Path, bytes: &[u8]) -> io::Result<Self> {
        let temporary =
            private_file_parent(path).join(format!(".mio-{:032x}", rand::random::<u128>()));
        let file = create_private_file(&temporary)?;
        let staged = Self {
            temporary,
            renamed: false,
            target: path.to_owned(),
        };
        // Drop the file before MoveFileExW on Windows.
        write_private_contents(file, bytes)?;
        Ok(staged)
    }

    pub(crate) fn replace(mut self) -> io::Result<()> {
        replace_file(&self.temporary, &self.target)?;
        self.renamed = true;
        Ok(())
    }

    /// Publish without overwriting. The caller still owes a directory sync.
    pub(crate) fn publish_new(self) -> io::Result<()> {
        #[cfg(all(test, unix))]
        faults::Fault::Publish.check(&self.target)?;
        publish_file(&self.temporary, &self.target)
    }
}

impl Drop for PrivateReplacement {
    fn drop(&mut self) {
        if !self.renamed {
            let _ = std::fs::remove_file(&self.temporary);
        }
    }
}

#[cfg(not(windows))]
pub(crate) fn sync_directory(path: &Path) -> io::Result<()> {
    #[cfg(all(unix, any(test, feature = "miocube-test-hooks")))]
    faults::Fault::DirectorySync.check(path)?;
    std::fs::File::open(path)?.sync_all()
}

#[cfg(all(unix, any(test, feature = "miocube-test-hooks")))]
pub(crate) mod faults {
    use super::*;
    use std::{collections::BTreeSet, sync::Mutex};

    // Blocking workers can run on different threads. Scope each failure to
    // the exact operation and path, and keep it armed across offline retries.
    static ACTIVE: Mutex<BTreeSet<(Fault, PathBuf)>> = Mutex::new(BTreeSet::new());

    #[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
    pub enum Fault {
        DirectorySync,
        #[cfg(test)]
        Publish,
        #[cfg(test)]
        ReadPause,
    }

    pub struct Guard(Fault, PathBuf);

    impl Fault {
        pub fn inject(self, path: &Path) -> Guard {
            let key = (self, path.to_owned());
            assert!(ACTIVE.lock().unwrap().insert(key.clone()));
            Guard(key.0, key.1)
        }

        pub(crate) fn check(self, path: &Path) -> io::Result<()> {
            if ACTIVE.lock().unwrap().contains(&(self, path.to_owned())) {
                return Err(io::Error::other("injected filesystem fault"));
            }
            Ok(())
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            ACTIVE.lock().unwrap().remove(&(self.0, self.1.clone()));
        }
    }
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

    #[cfg(windows)]
    #[test]
    fn account_private_creation_leaves_occupied_names_alone() {
        use account_private::Lifetime;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("occupied");
        fs::write(&path, b"original").unwrap();
        for lifetime in [Lifetime::Named, Lifetime::DeleteOnClose] {
            let error = account_private::create(&path, lifetime).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
            assert_eq!(fs::read(&path).unwrap(), b"original");
        }
    }

    #[test]
    fn private_snapshot_reopens_at_the_member_contact_byte_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("member.contacts.json");
        let open = || {
            let gate = crate::admission_gate::AdmissionGate::new(
                iroh::SecretKey::from_bytes(&[7; 32]).public(),
                crate::admission_proof::AdmissionScope::new([1; 32], 1),
                None,
            );
            crate::member_contacts::MemberContacts::open(
                dir.path().to_owned(),
                gate,
                Default::default(),
            )
        };
        let mut bytes = b"[]".to_vec();
        bytes.resize(64 * 1024, b' ');
        write_private_atomic(&path, &bytes).unwrap();
        assert_eq!(fs::read(&path).unwrap(), bytes);
        open().unwrap();
        // An oversized foreign image is still refused by the reader. Route
        // selection, not the generic atomic writer, must keep it within budget.
        bytes.push(b' ');
        fs::write(&path, &bytes).unwrap();
        assert_eq!(open().err().unwrap().kind(), io::ErrorKind::InvalidData);
        write_private_atomic(&path, b"[]").unwrap();
        open().unwrap();
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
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

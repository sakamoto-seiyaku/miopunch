//! Temporary file staging with explicit publication and automatic cleanup.

use std::{
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime},
};

const SPOOL_PREFIX: &str = ".miocube-spool-";
const SPOOL_SUFFIX: &str = ".tmp";

// Sequential clipboard reads don't use this budget. Only disk-backed staging does.
const MAX_SPOOL_BYTES: u64 = 256 * 1024 * 1024;
const MAX_ACTIVE_SPOOL_BYTES: u64 = 1024 * 1024 * 1024;
static SPOOL_BUDGET: SpoolBudget = SpoolBudget::new(MAX_SPOOL_BYTES, MAX_ACTIVE_SPOOL_BYTES);

pub(crate) struct SpoolBudget {
    per_spool: u64,
    total: u64,
    active: AtomicU64,
}

impl SpoolBudget {
    pub(crate) const fn new(per_spool: u64, total: u64) -> Self {
        Self {
            per_spool,
            total,
            active: AtomicU64::new(0),
        }
    }

    fn reserve(&self, len: u64) -> io::Result<()> {
        // Only the byte count is shared: it does not publish any file contents.
        self.active
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |active| {
                active.checked_add(len).filter(|&end| end <= self.total)
            })
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::FileTooLarge,
                    "process-wide temporary spool byte budget exceeded",
                )
            })?;
        Ok(())
    }
}

/// A sequentially populated backing file with independent offset reads.
/// Until committed, a named spool is removed when dropped.
pub struct SpoolFile {
    file: Option<File>,
    path: Option<PathBuf>,
    written_len: u64,
    reserved_len: u64,
    budget: &'static SpoolBudget,
}

impl SpoolFile {
    /// Atomically creates a new, empty spool in an existing directory.
    pub fn create_in(root: &Path) -> io::Result<Self> {
        Self::create_with(root, create_private_file)
    }

    fn create_with(root: &Path, open: impl Fn(&Path) -> io::Result<File>) -> io::Result<Self> {
        #[cfg(windows)]
        let root = &fs::canonicalize(root)?;
        for _ in 0..32 {
            let path = root.join(format!(
                "{SPOOL_PREFIX}{:032x}{SPOOL_SUFFIX}",
                rand::random::<u128>()
            ));
            match open(&path) {
                Ok(file) => return Ok(Self::new(file, Some(path))),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate a unique spool file",
        ))
    }

    /// Creates a spool in the current user's temporary directory.
    pub fn create_temp() -> io::Result<Self> {
        Self::create_in(&std::env::temp_dir())
    }

    /// Creates a private Windows TEMP spool that the OS removes on handle close.
    /// Use for staging that will never be published with `commit`.
    #[cfg(windows)]
    pub fn create_delete_on_close_temp() -> io::Result<Self> {
        Self::create_with(&std::env::temp_dir(), |path| {
            windows_create_private_file(path, true)
        })
    }

    /// Adopts an empty caller-created backing file, starting writes at offset zero.
    /// The caller is responsible for exclusive ownership and private creation.
    /// If supplied, `path` must identify that file and becomes owned by the spool.
    pub fn new(file: File, path: Option<PathBuf>) -> Self {
        Self {
            file: Some(file),
            path,
            written_len: 0,
            reserved_len: 0,
            budget: &SPOOL_BUDGET,
        }
    }

    #[cfg(test)]
    pub(crate) fn create_for_test(root: &Path, budget: &'static SpoolBudget) -> io::Result<Self> {
        let mut spool = Self::create_in(root)?;
        spool.budget = budget;
        Ok(spool)
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn written_len(&self) -> u64 {
        self.written_len
    }

    /// Checks that caller-supplied backing supports seeking before the reader
    /// abandons its in-memory window.
    #[cfg(any(windows, test))]
    pub(crate) fn rewind(&mut self) -> io::Result<()> {
        self.file_mut().rewind()
    }

    /// Appends at the end of the populated range regardless of previous reads.
    /// Returns `FileTooLarge` before writing if either disk byte limit would be exceeded.
    pub fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        let offset = self.written_len;
        let end = offset
            .checked_add(bytes.len() as u64)
            .filter(|&end| end <= self.budget.per_spool)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::FileTooLarge, "per-spool byte limit exceeded")
            })?;
        self.file_mut().seek(SeekFrom::Start(offset))?;
        if end > self.reserved_len {
            self.budget.reserve(end - self.reserved_len)?;
            // Own the reservation before writing, so even unwinding cannot leak it.
            self.reserved_len = end;
        }
        if let Err(error) = self.file_mut().write_all(bytes) {
            // write_all may have written a partial tail. Keep it charged until
            // truncation succeeds or the backing file is dropped.
            let file = self.file_mut();
            if file.metadata().is_ok_and(|metadata| metadata.len() <= offset)
                || file.set_len(offset).is_ok()
            {
                self.release_to(offset);
            }
            return Err(error);
        }
        self.written_len = end;
        Ok(())
    }

    pub fn read_at(&mut self, offset: u64, output: &mut [u8]) -> io::Result<usize> {
        let available = self.written_len.saturating_sub(offset);
        let len = available.min(output.len() as u64) as usize;
        if len == 0 {
            return Ok(0);
        }
        let file = self.file_mut();
        file.seek(SeekFrom::Start(offset))?;
        file.read(&mut output[..len])
    }

    pub fn read_exact_at(&mut self, offset: u64, output: &mut [u8]) -> io::Result<()> {
        if output.is_empty() {
            return Ok(());
        }
        if output.len() as u64 > self.written_len.saturating_sub(offset) {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let file = self.file_mut();
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(output)
    }

    /// Syncs the populated bytes and publishes them with one atomic rename.
    /// Stage in the destination directory: this never falls back to copying
    /// across filesystems. A failure before rename leaves the destination alone.
    pub fn commit(mut self, destination: &Path) -> io::Result<()> {
        let path = self.path.as_deref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot commit an unnamed spool",
            )
        })?;
        let file = self.file.take().expect("spool is open before commit");
        file.set_len(self.written_len)?;
        file.sync_all()?;
        drop(file);
        fs::rename(path, destination)?;
        self.path = None;
        Ok(())
    }

    fn file_mut(&mut self) -> &mut File {
        self.file.as_mut().expect("spool is open")
    }

    fn release_to(&mut self, len: u64) {
        self.budget
            .active
            .fetch_sub(self.reserved_len - len, Ordering::Relaxed);
        self.reserved_len = len;
    }
}

impl From<File> for SpoolFile {
    fn from(file: File) -> Self {
        Self::new(file, None)
    }
}

impl Drop for SpoolFile {
    fn drop(&mut self) {
        drop(self.file.take());
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
        self.release_to(0);
    }
}

#[cfg(not(windows))]
fn create_private_file(path: &Path) -> io::Result<File> {
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

#[cfg(windows)]
fn create_private_file(path: &Path) -> io::Result<File> {
    windows_create_private_file(path, false)
}

#[cfg(windows)]
fn windows_create_private_file(path: &Path, delete_on_close: bool) -> io::Result<File> {
    use std::{
        os::windows::{
            ffi::OsStrExt,
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
        },
        ptr::null_mut,
    };
    use windows_sys::Win32::{
        Foundation::{GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE},
        Security::{
            ACCESS_ALLOWED_ACE, ACL, ACL_REVISION, AddAccessAllowedAce, GetTokenInformation,
            InitializeAcl, InitializeSecurityDescriptor, SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR,
            SECURITY_MAX_SID_SIZE, SE_DACL_PROTECTED, SetSecurityDescriptorControl,
            SetSecurityDescriptorDacl, SetSecurityDescriptorOwner, TOKEN_QUERY, TOKEN_USER,
            TokenUser,
        },
        Storage::FileSystem::{
            CREATE_NEW, CreateFileW, DELETE, FILE_ALL_ACCESS, FILE_ATTRIBUTE_NORMAL,
            FILE_ATTRIBUTE_TEMPORARY, FILE_FLAG_DELETE_ON_CLOSE, GetVolumeInformationByHandleW,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };

    // Use the account SID, not the token's default owner (which can be an
    // administrators group). All buffers stay alive through CreateFileW.
    let mut token = null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    const TOKEN_USER_WORDS: usize =
        (size_of::<TOKEN_USER>() + SECURITY_MAX_SID_SIZE as usize).div_ceil(size_of::<usize>());
    let mut user = [0usize; TOKEN_USER_WORDS];
    let mut returned = 0;
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            user.as_mut_ptr().cast(),
            size_of_val(&user) as u32,
            &mut returned,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let sid = unsafe { (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid };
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
    let mut name: Vec<_> = path.as_os_str().encode_wide().collect();
    if name.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "NUL in spool path",
        ));
    }
    name.push(0);
    let (extra_access, flags) = if delete_on_close {
        (DELETE, FILE_ATTRIBUTE_TEMPORARY | FILE_FLAG_DELETE_ON_CLOSE)
    } else {
        (0, FILE_ATTRIBUTE_NORMAL)
    };
    let handle = unsafe {
        CreateFileW(
            name.as_ptr(),
            GENERIC_READ | GENERIC_WRITE | extra_access,
            0, // No other handles can read/write/delete the spool while it is open.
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
    const FILE_PERSISTENT_ACLS: u32 = 0x8;
    let mut fs_flags = 0;
    let error = if unsafe {
        GetVolumeInformationByHandleW(
            handle,
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            &mut fs_flags,
            null_mut(),
            0,
        )
    } == 0
    {
        io::Error::last_os_error()
    } else if fs_flags & FILE_PERSISTENT_ACLS == 0 {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "spool volume does not enforce ACLs",
        )
    } else {
        return Ok(file);
    };
    drop(file);
    let _ = fs::remove_file(path);
    Err(error)
}

/// Removes old, regular files created by [`SpoolFile::create_in`] from `root`.
/// Run at startup in a dedicated directory before starting any spool writers;
/// file age alone cannot distinguish an orphan from an idle live writer.
pub fn cleanup_stale_spools(root: &Path, min_age: Duration) -> io::Result<usize> {
    let now = SystemTime::now();
    let mut removed = 0;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|name| name.strip_prefix(SPOOL_PREFIX))
            .and_then(|name| name.strip_suffix(SPOOL_SUFFIX))
        else {
            continue;
        };
        if id.len() != 32
            || !id
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        {
            continue;
        }

        // Do not follow symlinks or reparse points while deciding what to remove.
        let path = entry.path();
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        if !metadata.is_file()
            || !now
                .duration_since(metadata.modified()?)
                .is_ok_and(|age| age >= min_age)
        {
            continue;
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
            if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                continue;
            }
        }
        match fs::remove_file(&path) {
            Ok(()) => removed += 1,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::HashSet, sync::Barrier, thread};

    #[test]
    fn append_rejects_per_spool_overflow_without_writing_or_charging_it() {
        static BUDGET: SpoolBudget = SpoolBudget::new(4, 8);
        let dir = tempfile::tempdir().unwrap();
        let mut spool = SpoolFile::create_for_test(dir.path(), &BUDGET).unwrap();
        spool.append(b"1234").unwrap();

        let error = spool.append(b"5").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::FileTooLarge);
        assert!(error.to_string().contains("per-spool"));
        assert_eq!(spool.written_len(), 4);
        assert_eq!(spool.file_mut().metadata().unwrap().len(), 4);
        assert_eq!(BUDGET.active.load(Ordering::Relaxed), 4);
    }

    #[test]
    fn aggregate_budget_is_shared_and_reclaimed_on_drop() {
        static BUDGET: SpoolBudget = SpoolBudget::new(4, 6);
        let dir = tempfile::tempdir().unwrap();
        let mut first = SpoolFile::create_for_test(dir.path(), &BUDGET).unwrap();
        let mut second = SpoolFile::create_for_test(dir.path(), &BUDGET).unwrap();
        first.append(b"1234").unwrap();
        second.append(b"56").unwrap();

        let error = second.append(b"78").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::FileTooLarge);
        assert!(error.to_string().contains("process-wide"));
        assert_eq!(second.file_mut().metadata().unwrap().len(), 2);
        drop(first);
        second.append(b"78").unwrap();
        assert_eq!(second.written_len(), 4);
        drop(second);
        assert_eq!(BUDGET.active.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn failed_write_to_read_only_backing_releases_unused_reservation() {
        static BUDGET: SpoolBudget = SpoolBudget::new(4, 4);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("read-only-backing");
        File::create(&path).unwrap();
        let mut spool = SpoolFile::new(File::open(&path).unwrap(), Some(path));
        spool.budget = &BUDGET;

        assert!(spool.append(b"1234").is_err());
        assert_eq!(spool.written_len(), 0);
        assert_eq!(BUDGET.active.load(Ordering::Relaxed), 0);
    }

    #[cfg(windows)]
    #[test]
    fn windows_spool_has_one_protected_allow_ace_for_the_file_owner() {
        use std::{ffi::c_void, os::windows::ffi::OsStrExt, ptr::null_mut};
        use windows_sys::Win32::{
            Security::{
                ACCESS_ALLOWED_ACE, DACL_SECURITY_INFORMATION, EqualSid, GetAce,
                GetFileSecurityW, GetSecurityDescriptorControl, GetSecurityDescriptorDacl,
                GetSecurityDescriptorOwner, OWNER_SECURITY_INFORMATION, SE_DACL_PROTECTED,
            },
            Storage::FileSystem::FILE_ALL_ACCESS,
        };

        let dir = tempfile::tempdir().unwrap();
        let mut spool = SpoolFile::create_in(dir.path()).unwrap();
        drop(spool.file.take());
        let name: Vec<_> = spool
            .path()
            .unwrap()
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut descriptor = [0usize; 64];
        let sd = descriptor.as_mut_ptr().cast();
        let mut needed = 0;
        unsafe {
            assert_ne!(
                GetFileSecurityW(
                    name.as_ptr(),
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
            assert_ne!(GetSecurityDescriptorOwner(sd, &mut owner, &mut defaulted), 0);
            assert!(!owner.is_null());

            let mut ace: *mut c_void = null_mut();
            assert_ne!(GetAce(dacl, 0, &mut ace), 0);
            let ace = ace.cast::<ACCESS_ALLOWED_ACE>();
            assert_eq!((*ace).Header.AceType, 0); // ACCESS_ALLOWED_ACE_TYPE
            assert_eq!((*ace).Header.AceFlags, 0);
            assert_eq!((*ace).Mask, FILE_ALL_ACCESS);
            assert_ne!(EqualSid(owner, (&raw mut (*ace).SidStart).cast()), 0);
        }
    }

    #[test]
    fn concurrent_spool_creation_is_unique() {
        let dir = tempfile::tempdir().unwrap();
        let barrier = Barrier::new(8);
        let spools = thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        SpoolFile::create_in(dir.path()).unwrap()
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect::<Vec<_>>()
        });
        let paths: HashSet<_> = spools.iter().map(|spool| spool.path().unwrap()).collect();
        assert_eq!(paths.len(), 8);
        assert!(paths.iter().all(|path| path.is_file()));
    }

    #[test]
    fn offset_reads_and_rewinds_do_not_change_append_position() {
        let dir = tempfile::tempdir().unwrap();
        let mut spool = SpoolFile::create_in(dir.path()).unwrap();
        spool.append(b"abcdef").unwrap();
        let mut pair = [0; 2];
        spool.read_exact_at(4, &mut pair).unwrap();
        assert_eq!(&pair, b"ef");
        spool.read_exact_at(1, &mut pair).unwrap();
        assert_eq!(&pair, b"bc");
        spool.append(b"gh").unwrap();
        assert_eq!(spool.written_len(), 8);
        assert_eq!(spool.read_at(6, &mut pair).unwrap(), 2);
        assert_eq!(&pair, b"gh");
        assert_eq!(spool.read_at(8, &mut pair).unwrap(), 0);
        assert_eq!(
            spool.read_exact_at(7, &mut pair).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn drop_closes_and_removes_uncommitted_spool() {
        let dir = tempfile::tempdir().unwrap();
        let spool = SpoolFile::create_in(dir.path()).unwrap();
        let path = spool.path().unwrap().to_owned();
        assert!(path.exists());
        drop(spool);
        assert!(!path.exists());
    }

    #[test]
    fn commit_atomically_replaces_destination_and_keeps_published_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("published");
        fs::write(&destination, b"old").unwrap();
        let mut spool = SpoolFile::create_in(dir.path()).unwrap();
        let temporary = spool.path().unwrap().to_owned();
        spool.append(b"new").unwrap();
        assert_eq!(fs::read(&destination).unwrap(), b"old");
        spool.commit(&destination).unwrap();
        assert!(!temporary.exists());
        assert_eq!(fs::read(&destination).unwrap(), b"new");
    }

    #[test]
    fn cleanup_removes_only_stale_spool_files() {
        let dir = tempfile::tempdir().unwrap();
        let orphan = dir
            .path()
            .join(format!("{SPOOL_PREFIX}{:032x}{SPOOL_SUFFIX}", 1));
        let other = dir.path().join(".miocube-spool-backup.tmp");
        let subdir = dir
            .path()
            .join(format!("{SPOOL_PREFIX}{:032x}{SPOOL_SUFFIX}", 2));
        let file = File::create(&orphan).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(7200))
            .unwrap();
        drop(file);
        fs::write(&other, b"unrelated").unwrap();
        fs::create_dir(&subdir).unwrap();
        let fresh = SpoolFile::create_in(dir.path()).unwrap();

        assert_eq!(
            cleanup_stale_spools(dir.path(), Duration::from_secs(3600)).unwrap(),
            1
        );
        assert!(!orphan.exists());
        assert!(other.exists());
        assert!(subdir.is_dir());
        assert!(fresh.path().unwrap().is_file());
    }
}

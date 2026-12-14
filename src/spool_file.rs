//! Temporary file staging with explicit publication and automatic cleanup.

use std::{
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime},
};

#[cfg(windows)]
use crate::native_files::account_private::{self, Lifetime};

const SPOOL_PREFIX: &str = ".miocube-spool-";
const SPOOL_SUFFIX: &str = ".tmp";

// Sequential clipboard reads don't use this budget. Only disk-backed staging does.
pub(crate) const MAX_SPOOL_BYTES: u64 = miocube_types::host_ipc::MAX_STAGED_FILE_BYTES;
const MAX_ACTIVE_SPOOL_BYTES: u64 = miocube_types::host_ipc::MAX_PROCESS_STAGED_BYTES;
pub(crate) static SPOOL_BUDGET: SpoolBudget =
    SpoolBudget::new(MAX_SPOOL_BYTES, MAX_ACTIVE_SPOOL_BYTES);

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

    pub(crate) fn reserve_file(&'static self, len: u64) -> Result<SpoolReservation, SpoolLimit> {
        let mut reservation = SpoolReservation {
            budget: self,
            len: 0,
        };
        reservation.grow_to(len)?;
        Ok(reservation)
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum SpoolLimit {
    #[error("per-spool byte limit exceeded")]
    PerFile,
    #[error("process-wide temporary spool byte budget exceeded")]
    Process,
}

impl From<SpoolLimit> for io::Error {
    fn from(limit: SpoolLimit) -> Self {
        Self::new(io::ErrorKind::FileTooLarge, limit)
    }
}

/// A charge for one backing file. Moving it never touches the shared counter.
pub(crate) struct SpoolReservation {
    budget: &'static SpoolBudget,
    len: u64,
}

impl Default for SpoolReservation {
    fn default() -> Self {
        Self {
            budget: &SPOOL_BUDGET,
            len: 0,
        }
    }
}

impl SpoolReservation {
    fn grow_to(&mut self, len: u64) -> Result<(), SpoolLimit> {
        if len > self.budget.per_spool {
            return Err(SpoolLimit::PerFile);
        }
        if len > self.len {
            let extra = len - self.len;
            // Only the byte count is shared: it does not publish any file contents.
            self.budget
                .active
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |active| {
                    active
                        .checked_add(extra)
                        .filter(|&end| end <= self.budget.total)
                })
                .map_err(|_| SpoolLimit::Process)?;
            self.len = len;
        }
        Ok(())
    }

    fn release_to(&mut self, len: u64) {
        if self.len > len {
            self.budget
                .active
                .fetch_sub(self.len - len, Ordering::Relaxed);
            self.len = len;
        }
    }
}

impl Drop for SpoolReservation {
    fn drop(&mut self) {
        self.release_to(0);
    }
}

/// A sequentially populated backing file with independent offset reads.
/// Until committed, a named spool is removed when dropped.
pub struct SpoolFile {
    file: Option<File>,
    path: Option<PathBuf>,
    #[cfg(windows)]
    lifetime: Lifetime,
    cursor: Option<u64>,
    written_len: u64,
    reservation: SpoolReservation,
}

impl SpoolFile {
    /// Atomically creates a named spool in an existing directory, for callers
    /// that need a path or will publish it with `commit`.
    pub fn create_in(root: &Path) -> io::Result<Self> {
        #[cfg(windows)]
        return Self::create_windows_in(root, Lifetime::Named);
        #[cfg(not(windows))]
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
        Self::create_windows_in(&std::env::temp_dir(), Lifetime::DeleteOnClose)
    }

    #[cfg(windows)]
    fn create_windows_in(root: &Path, lifetime: Lifetime) -> io::Result<Self> {
        let mut spool = Self::create_with(root, |path| account_private::create(path, lifetime))?;
        spool.lifetime = lifetime;
        Ok(spool)
    }

    /// Adopts an empty caller-created backing file, starting writes at offset zero.
    /// The caller is responsible for exclusive ownership and private creation.
    /// If supplied, `path` must identify that file and becomes owned by the spool.
    pub fn new(file: File, path: Option<PathBuf>) -> Self {
        Self {
            file: Some(file),
            path,
            #[cfg(windows)]
            lifetime: Lifetime::Named,
            cursor: None,
            written_len: 0,
            reservation: SpoolReservation::default(),
        }
    }

    /// Staging for readback only (uploads, reselected sources, and download
    /// snapshots). The OS reclaims the bytes with the last open handle, even
    /// if the process exits without running Drop. This spool cannot be renamed.
    pub(crate) fn create_in_with_budget(
        root: &Path,
        budget: &'static SpoolBudget,
    ) -> io::Result<Self> {
        #[cfg(windows)]
        let mut spool = Self::create_windows_in(root, Lifetime::DeleteOnClose)?;
        #[cfg(not(windows))]
        let mut spool = {
            let mut spool = Self::create_in(root)?;
            // Unlink while the file is still empty: no request bytes can
            // reach a named spool, even if the process dies during creation.
            fs::remove_file(spool.path().expect("new named spool"))?;
            spool.path = None;
            spool
        };
        spool.reservation.budget = budget;
        Ok(spool)
    }

    #[cfg(test)]
    pub(crate) fn create_for_test(root: &Path, budget: &'static SpoolBudget) -> io::Result<Self> {
        let mut spool = Self::create_in(root)?;
        spool.reservation.budget = budget;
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
        self.cursor = None;
        self.file_mut().rewind()?;
        self.cursor = Some(0);
        Ok(())
    }

    // Take the cursor before I/O: even a partial failure forces the next seek.
    fn position(&mut self, offset: u64) -> io::Result<()> {
        if self.cursor.take() != Some(offset) {
            self.file_mut().seek(SeekFrom::Start(offset))?;
        }
        Ok(())
    }

    /// Appends at the end of the populated range regardless of previous reads.
    /// Returns `FileTooLarge` before writing if either disk byte limit would be exceeded.
    pub fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        let offset = self.written_len;
        let end = offset
            .checked_add(bytes.len() as u64)
            .ok_or(SpoolLimit::PerFile)?;
        // A previous failed write may still have a charged partial tail.
        let previous_len = self.reservation.len;
        self.reservation.grow_to(end)?;
        if let Err(error) = self.position(offset) {
            self.reservation.release_to(previous_len);
            return Err(error);
        }
        if let Err(error) = self.file_mut().write_all(bytes) {
            // write_all may have written a partial tail. Keep it charged until
            // truncation succeeds or the backing file is dropped.
            let file = self.file_mut();
            if file
                .metadata()
                .is_ok_and(|metadata| metadata.len() <= offset)
                || file.set_len(offset).is_ok()
            {
                self.reservation.release_to(offset);
            }
            return Err(error);
        }
        self.cursor = Some(end);
        self.written_len = end;
        Ok(())
    }

    pub fn read_at(&mut self, offset: u64, output: &mut [u8]) -> io::Result<usize> {
        let available = self.written_len.saturating_sub(offset);
        let len = available.min(output.len() as u64) as usize;
        if len == 0 {
            return Ok(0);
        }
        self.position(offset)?;
        let count = self.file_mut().read(&mut output[..len])?;
        self.cursor = Some(offset + count as u64);
        Ok(count)
    }

    pub fn read_exact_at(&mut self, offset: u64, output: &mut [u8]) -> io::Result<()> {
        if output.is_empty() {
            return Ok(());
        }
        if output.len() as u64 > self.written_len.saturating_sub(offset) {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.position(offset)?;
        self.file_mut().read_exact(output)?;
        self.cursor = Some(offset + output.len() as u64);
        Ok(())
    }

    /// Syncs the populated bytes and publishes them with one atomic rename.
    /// Stage in the destination directory: this never falls back to copying
    /// across filesystems. A failure before rename leaves the destination alone.
    pub fn commit(self, destination: &Path) -> io::Result<()> {
        self.commit_with_reservation(destination).map(drop)
    }

    /// Renames a file that remains temporary and transfers its existing charge.
    pub(crate) fn commit_with_reservation(
        mut self,
        destination: &Path,
    ) -> io::Result<SpoolReservation> {
        #[cfg(windows)]
        if let Lifetime::DeleteOnClose = self.lifetime {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot commit a delete-on-close spool",
            ));
        }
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
        self.reservation.release_to(self.written_len);
        Ok(std::mem::take(&mut self.reservation))
    }

    fn file_mut(&mut self) -> &mut File {
        self.file.as_mut().expect("spool is open")
    }
}

/// Private staging with no externally supplied handle or path. Only append
/// advances the digest; sealing consumes the sole writer.
pub(crate) struct UploadSpool {
    spool: SpoolFile,
    digest: sha2::Sha256,
}

pub(crate) struct SealedUpload {
    spool: SpoolFile,
    digest: String,
}

impl UploadSpool {
    pub(crate) fn create(root: &Path, budget: &'static SpoolBudget) -> io::Result<Self> {
        Ok(Self {
            spool: SpoolFile::create_in_with_budget(root, budget)?,
            digest: Default::default(),
        })
    }

    pub(crate) fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        use sha2::Digest;
        self.spool.append(bytes)?;
        self.digest.update(bytes);
        Ok(())
    }

    pub(crate) fn seal(mut self, len: u64, sha256: &str) -> io::Result<SealedUpload> {
        use sha2::Digest;
        let digest = hex::encode(self.digest.finalize());
        if self.spool.written_len != len
            || self.spool.file_mut().metadata()?.len() != len
            || digest != sha256
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(SealedUpload {
            spool: self.spool,
            digest,
        })
    }
}

impl SealedUpload {
    pub(crate) fn metadata(&self) -> (u64, &str) {
        (self.spool.written_len, &self.digest)
    }

    pub(crate) fn into_reader(self) -> SpoolFile {
        self.spool
    }

    /// Independent download readback on the same handle and reservation.
    pub(crate) fn verify(mut self) -> io::Result<SpoolFile> {
        use sha2::Digest;
        let mut digest = sha2::Sha256::default();
        let mut buf = zeroize::Zeroizing::new(vec![0; 256 * 1024]);
        let mut offset = 0;
        while offset < self.spool.written_len {
            let count = self.spool.read_at(offset, &mut buf)?;
            if count == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            digest.update(&buf[..count]);
            offset += count as u64;
        }
        if hex::encode(digest.finalize()) != self.digest {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(self.spool)
    }
}

impl From<File> for SpoolFile {
    fn from(file: File) -> Self {
        Self::new(file, None)
    }
}

impl Drop for SpoolFile {
    fn drop(&mut self) {
        // For OS-managed deletion, the name is free for reuse as soon as the handle closes.
        #[cfg(windows)]
        if let Lifetime::DeleteOnClose = self.lifetime {
            self.path = None;
        }
        drop(self.file.take());
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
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

/// Removes old, regular files created by [`SpoolFile::create_in`] from `root`.
/// Run at startup in a dedicated directory before starting any spool writers;
/// file age alone cannot distinguish an orphan from an idle live writer.
/// A zero age removes all recognized spools, regardless of timestamp.
pub fn cleanup_stale_spools(root: &Path, min_age: Duration) -> io::Result<usize> {
    let now = SystemTime::now();
    let mut removed = 0;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if !is_spool_name(&entry.file_name()) {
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
            || (!min_age.is_zero()
                && !now
                    .duration_since(metadata.modified()?)
                    .is_ok_and(|age| age >= min_age))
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

pub(crate) fn is_spool_name(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .and_then(|name| name.strip_prefix(SPOOL_PREFIX))
        .and_then(|name| name.strip_suffix(SPOOL_SUFFIX))
        .is_some_and(|id| crate::file_transfer::is_lowercase_hex(id, 32))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::HashSet, sync::Barrier, thread};

    #[test]
    fn readback_spool_cannot_be_published_and_uses_handle_lifetime() {
        static BUDGET: SpoolBudget = SpoolBudget::new(4, 4);
        let dir = tempfile::tempdir().unwrap();
        let mut spool = SpoolFile::create_in_with_budget(dir.path(), &BUDGET).unwrap();
        #[cfg(windows)]
        let temporary = spool.path().unwrap().to_owned();

        spool.append(b"body").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let metadata = spool.file_mut().metadata().unwrap();
            assert_eq!(metadata.nlink(), 0);
            assert_eq!(metadata.mode() & 0o777, 0o600);
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        }
        #[cfg(windows)]
        account_private::assert_private(spool.file_mut());
        assert!(matches!(BUDGET.reserve_file(1), Err(SpoolLimit::Process)));
        let mut bytes = [0; 4];
        spool.read_exact_at(0, &mut bytes).unwrap();
        assert_eq!(&bytes, b"body");

        let destination = dir.path().join("published");
        fs::write(&destination, b"keep").unwrap();
        assert_eq!(
            spool.commit(&destination).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(fs::read(destination).unwrap(), b"keep");
        assert_eq!(BUDGET.active.load(Ordering::Relaxed), 0);
        #[cfg(windows)]
        assert!(!temporary.try_exists().unwrap());
    }

    #[test]
    fn sealed_readback_keeps_one_charge_and_checks_the_declaration() {
        static BUDGET: SpoolBudget = SpoolBudget::new(4, 4);
        let dir = tempfile::tempdir().unwrap();
        let mut upload = UploadSpool::create(dir.path(), &BUDGET).unwrap();
        upload.append(b"ab").unwrap();
        upload.append(b"cd").unwrap();
        use sha2::Digest;
        let hash = hex::encode(sha2::Sha256::digest(b"abcd"));
        let sealed = upload.seal(4, &hash).unwrap();
        assert_eq!(sealed.metadata(), (4, hash.as_str()));
        let spool = sealed.verify().unwrap();
        assert_eq!(BUDGET.active.load(Ordering::Relaxed), 4);
        drop(spool);
        let mut upload = UploadSpool::create(dir.path(), &BUDGET).unwrap();
        upload.append(b"abce").unwrap();
        assert!(upload.seal(4, &hash).is_err());
        assert_eq!(BUDGET.active.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn staging_shares_the_upload_budget_and_releases_only_with_the_last_reader() {
        use crate::file_transfer::FileError;
        use std::sync::Arc;
        static BUDGET: SpoolBudget = SpoolBudget::new(4, 8);
        let reserve = |sizes| {
            crate::file_transfer::reserve_staging(sizes, |size| {
                BUDGET.reserve_file(size).map_err(|limit| match limit {
                    SpoolLimit::PerFile => FileError::InvalidFile,
                    SpoolLimit::Process => FileError::Busy,
                })
            })
        };
        let upload = BUDGET.reserve_file(3).unwrap();
        assert!(matches!(reserve([1, 5]), Err(FileError::InvalidFile)));
        assert!(matches!(reserve([4, 2]), Err(FileError::Busy)));
        let staged = Arc::new(reserve([4, 1]).unwrap());
        let reader = staged.clone();
        drop(staged);
        assert!(matches!(BUDGET.reserve_file(1), Err(SpoolLimit::Process)));
        drop(reader);
        assert_eq!(BUDGET.active.load(Ordering::Relaxed), 3);
        drop(upload);
        assert!(reserve([4, 4]).is_ok());
    }

    #[test]
    fn four_maximum_files_fit_the_production_limits_exactly() {
        static BUDGET: SpoolBudget = SpoolBudget::new(MAX_SPOOL_BYTES, MAX_ACTIVE_SPOOL_BYTES);
        assert_eq!(SPOOL_BUDGET.per_spool, 268_435_456);
        assert_eq!(SPOOL_BUDGET.total, 1_073_741_824);
        let full = (0..4)
            .map(|_| BUDGET.reserve_file(268_435_456).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(BUDGET.active.load(Ordering::Relaxed), 1_073_741_824);
        assert!(matches!(BUDGET.reserve_file(1), Err(SpoolLimit::Process)));
        assert!(matches!(
            BUDGET.reserve_file(268_435_457),
            Err(SpoolLimit::PerFile)
        ));
        drop(full);
        assert_eq!(BUDGET.active.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn failed_rename_refunds_the_spool_and_final_publication_releases_its_charge() {
        static BUDGET: SpoolBudget = SpoolBudget::new(4, 4);
        let dir = tempfile::tempdir().unwrap();
        let mut spool = SpoolFile::create_for_test(dir.path(), &BUDGET).unwrap();
        let temporary = spool.path().unwrap().to_owned();
        spool.append(b"full").unwrap();
        assert!(spool.commit_with_reservation(dir.path()).is_err());
        assert!(!temporary.exists());

        let mut retry = SpoolFile::create_for_test(dir.path(), &BUDGET).unwrap();
        retry.append(b"full").unwrap();
        let published = dir.path().join("published");
        retry.commit(&published).unwrap();
        assert_eq!(BUDGET.active.load(Ordering::Relaxed), 0);
        assert_eq!(fs::read(published).unwrap(), b"full");
    }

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
        spool.reservation.budget = &BUDGET;

        assert!(spool.append(b"1234").is_err());
        assert_eq!(spool.written_len(), 0);
        assert_eq!(BUDGET.active.load(Ordering::Relaxed), 0);
    }

    #[cfg(windows)]
    #[test]
    fn delete_on_close_spool_is_private_and_only_removes_its_own_file() {
        let mut spool = SpoolFile::create_delete_on_close_temp().unwrap();
        let path = spool.path().unwrap().to_owned();
        account_private::assert_private(spool.file_mut());
        drop(spool.file.take());
        assert!(!path.try_exists().unwrap());
        drop(File::create_new(&path).unwrap());
        drop(spool);
        assert!(path.is_file());
        fs::remove_file(path).unwrap();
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
        #[cfg(windows)]
        account_private::assert_private(spool.file_mut());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&temporary).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        spool.commit(&destination).unwrap();
        #[cfg(windows)]
        account_private::assert_private(&File::open(&destination).unwrap());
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

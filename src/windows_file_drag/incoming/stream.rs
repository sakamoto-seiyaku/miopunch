use super::{ApartmentLifetime, STAGE_INACTIVITY_TIMEOUT, SaveDrop, data::Extraction};
use crate::{
    native_client::ClientError,
    native_file_transfer::tree_fs,
    windows_clipboard_com::{copy_chunk, copy_stream_to, stream_stat, write_if_present},
};
use std::{
    ffi::c_void,
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::{Component, Path, PathBuf},
    sync::{Arc, Condvar, Mutex, atomic::Ordering},
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;
use windows::{
    Win32::{
        Foundation::{
            E_POINTER, S_FALSE, S_OK, STG_E_ACCESSDENIED, STG_E_INVALIDFUNCTION, STG_E_READFAULT,
            STG_E_SEEKERROR,
        },
        System::{
            Com::{
                ISequentialStream_Impl, IStream, IStream_Impl, LOCKTYPE, STATFLAG, STATSTG, STGC,
                STREAM_SEEK, STREAM_SEEK_CUR, STREAM_SEEK_END, STREAM_SEEK_SET,
            },
            Threading::GetCurrentThreadId,
        },
        UI::WindowsAndMessaging::{
            DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage, WM_QUIT,
        },
    },
    core::{HRESULT, Ref, Result, implement},
};

const STAGE_WAIT_SLICE: Duration = Duration::from_millis(25);
const STAGE_PROGRESS_INTERVAL: Duration = Duration::from_millis(250);

struct StagingStatus {
    outcome: Option<bool>,
    bytes: u64,
    last_progress: Instant,
}

impl StagingStatus {
    fn new(outcome: Option<bool>) -> Self {
        Self {
            outcome,
            bytes: 0,
            last_progress: Instant::now(),
        }
    }

    fn remaining(&self, now: Instant, timeout: Duration) -> Duration {
        timeout.saturating_sub(now.saturating_duration_since(self.last_progress))
    }

    fn observe(&mut self, bytes: u64, now: Instant) -> bool {
        // A resumed writer may truncate back to a checkpoint. Start measuring
        // new bytes from there immediately, not from its previous high-water mark.
        let advanced = bytes > self.bytes;
        self.bytes = bytes;
        if advanced {
            self.last_progress = now;
        }
        advanced
    }
}

pub(super) struct StagedSelection {
    // Shared by the writer, IDataObject and every IStream clone. Released
    // only after the final owner has attempted directory cleanup.
    _reservations: Vec<crate::spool_file::SpoolReservation>,
    directory: PathBuf,
    status: Mutex<StagingStatus>,
    ready: Condvar,
    cancel: CancellationToken,
    lifetime: Arc<ApartmentLifetime>,
}

impl StagedSelection {
    pub(super) fn receive(
        save: SaveDrop,
        reservations: Vec<crate::spool_file::SpoolReservation>,
        lifetime: Arc<ApartmentLifetime>,
        cancel: CancellationToken,
        extraction: Arc<Extraction>,
        executor: &tokio::runtime::Handle,
    ) -> std::result::Result<Arc<Self>, ClientError> {
        let directory = std::env::temp_dir().join(format!(
            "MioCube-Drop-{}",
            hex::encode(rand::random::<[u8; 16]>())
        ));
        fs::create_dir(&directory)?;
        lifetime.note_activity();
        let staged = Arc::new(Self {
            _reservations: reservations,
            directory,
            status: Mutex::new(StagingStatus::new(None)),
            ready: Condvar::new(),
            cancel,
            lifetime,
        });
        let mut result = save(staged.directory.clone())?;
        let running = StagingCompletion {
            staged: staged.clone(),
            extraction,
        };
        executor.spawn(async move {
            let staged = &running.staged;
            let _io = staged.lifetime.begin_io();
            let mut probe = tokio::time::interval(STAGE_PROGRESS_INTERVAL);
            let saved = loop {
                tokio::select! {
                    biased;
                    result = &mut result => break matches!(result, Ok(Ok(()))),
                    _ = staged.cancel.cancelled() => break false,
                    _ = probe.tick() => {
                        if staged.lifetime.stopping.load(Ordering::Acquire) {
                            break false;
                        }
                        let directory = staged.directory.clone();
                        let bytes = tokio::task::spawn_blocking(move || staged_bytes(&directory)).await;
                        let mut status = staged.status.lock().unwrap();
                        let now = Instant::now();
                        if let Ok(Some(bytes)) = bytes && status.observe(bytes, now) {
                            staged.lifetime.note_activity();
                            staged.ready.notify_all();
                        }
                        if status.remaining(now, STAGE_INACTIVITY_TIMEOUT).is_zero() {
                            break false;
                        }
                    }
                }
            };
            running.complete(saved);
        });
        Ok(staged)
    }

    pub(super) fn stream(self: &Arc<Self>, name: &str, size: u64) -> IStream {
        self.lifetime.note_activity();
        FileStream {
            cursor: Mutex::new(FileCursor::default()),
            staged: self.clone(),
            name: name.to_owned(),
            size,
        }
        .into()
    }

    fn open(&self, name: &str, size: u64) -> Result<File> {
        self.open_with_timeout(name, size, STAGE_INACTIVITY_TIMEOUT)
    }

    fn open_with_timeout(&self, name: &str, size: u64, timeout: Duration) -> Result<File> {
        let parts = safe_staged_components(name)?;
        let _io = self.lifetime.begin_io();
        let on_sta = self.lifetime.thread_id != 0
            && unsafe { GetCurrentThreadId() } == self.lifetime.thread_id;
        loop {
            let status = self.status.lock().unwrap();
            let outcome = status.outcome;
            if outcome == Some(false)
                || (outcome.is_none() && self.cancel.is_cancelled())
                || self.lifetime.stopping.load(Ordering::Acquire)
            {
                return Err(STG_E_READFAULT.into());
            }
            // Files publishes a root only after verifying it. A flat file
            // can be read immediately; a nested file waits for its tree's
            // atomic publication, never an unpublished .partial path.
            if let Some(file) = find_staged_file(&self.directory, &parts)? {
                if file.metadata().map_err(read_error)?.len() != size {
                    return Err(STG_E_READFAULT.into());
                }
                return Ok(file);
            }
            if outcome == Some(true) {
                return Err(STG_E_READFAULT.into());
            }
            let remaining = status.remaining(Instant::now(), timeout);
            if remaining.is_zero() {
                drop(status);
                self.cancel.cancel();
                return Err(STG_E_READFAULT.into());
            }
            drop(
                self.ready
                    .wait_timeout(status, remaining.min(STAGE_WAIT_SLICE))
                    .unwrap(),
            );
            if on_sta {
                // Do not drain an unbounded queue before checking cancellation
                // again. No stream cursor or staging state is borrowed here.
                let mut message = MSG::default();
                unsafe {
                    for _ in 0..32 {
                        if !PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                            break;
                        }
                        if message.message == WM_QUIT {
                            self.lifetime.stopping.store(true, Ordering::Release);
                            self.cancel.cancel();
                            return Err(STG_E_READFAULT.into());
                        }
                        let _ = TranslateMessage(&message);
                        DispatchMessageW(&message);
                    }
                }
            }
        }
    }
}

// Probe the private Files staging directory for byte progress, including
// partial trees. Only the separately validated final paths are ever read by OLE.
fn staged_bytes(directory: &Path) -> Option<u64> {
    let mut pending = vec![open_staged_root(directory).ok()?];
    let mut bytes = 0u64;
    while let Some(dir) = pending.pop() {
        for name in tree_fs::names(&dir).ok()? {
            let file = match tree_fs::open_child(&dir, &name) {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
                Err(_) => continue,
            };
            let metadata = file.metadata().ok()?;
            check_staged_object(&metadata).ok()?;
            if metadata.is_dir() {
                pending.push(file);
            } else if metadata.is_file() {
                bytes = bytes.saturating_add(metadata.len());
            }
        }
    }
    Some(bytes)
}

fn safe_staged_components(name: &str) -> Result<Vec<&str>> {
    let rel = Path::new(name);
    if rel.is_absolute() {
        return Err(STG_E_ACCESSDENIED.into());
    }
    let mut parts = Vec::new();
    for component in rel.components() {
        match component {
            Component::Normal(part) => {
                let part = part.to_str().ok_or(STG_E_ACCESSDENIED)?;
                tree_fs::component(part)
                    .map_err(|_| windows::core::Error::from(STG_E_ACCESSDENIED))?;
                parts.push(part);
            }
            _ => return Err(STG_E_ACCESSDENIED.into()),
        }
    }
    if parts.is_empty() {
        return Err(STG_E_ACCESSDENIED.into());
    }
    Ok(parts)
}

#[cfg(test)]
fn safe_staged_path(root: &Path, name: &str) -> Result<PathBuf> {
    let parts = safe_staged_components(name)?;
    let mut path = root.to_path_buf();
    for part in parts {
        path.push(part);
    }
    Ok(path)
}

fn check_staged_object(metadata: &fs::Metadata) -> Result<()> {
    use std::os::windows::fs::MetadataExt;
    if metadata.file_attributes()
        & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
        != 0
    {
        return Err(STG_E_ACCESSDENIED.into());
    }
    tree_fs::check_object(metadata).map_err(read_error)
}

fn open_staged_root(root: &Path) -> Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(root)
        .map_err(read_error)?;
    let metadata = file.metadata().map_err(read_error)?;
    check_staged_object(&metadata)?;
    if !metadata.is_dir() {
        return Err(STG_E_READFAULT.into());
    }
    Ok(file)
}

fn find_staged_file(root: &Path, parts: &[&str]) -> Result<Option<File>> {
    let Some((leaf, dirs)) = parts.split_last() else {
        return Err(STG_E_ACCESSDENIED.into());
    };
    let child = |parent: &File, name: &str| match tree_fs::open_child(parent, name) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(read_error(error)),
    };
    let mut handle = open_staged_root(root)?;
    for dir in dirs {
        let Some(next) = child(&handle, dir)? else {
            return Ok(None);
        };
        let metadata = next.metadata().map_err(read_error)?;
        check_staged_object(&metadata)?;
        if !metadata.is_dir() {
            return Err(STG_E_READFAULT.into());
        }
        handle = next;
    }
    let Some(file) = child(&handle, leaf)? else {
        return Ok(None);
    };
    let metadata = file.metadata().map_err(read_error)?;
    check_staged_object(&metadata)?;
    if !metadata.is_file() {
        return Err(STG_E_READFAULT.into());
    }
    Ok(Some(file))
}

#[cfg(test)]
fn open_staged_file(root: &Path, parts: &[&str]) -> Result<File> {
    find_staged_file(root, parts)?.ok_or_else(|| STG_E_READFAULT.into())
}

// Release synchronous COM readers even if runtime shutdown drops the job.
struct StagingCompletion {
    staged: Arc<StagedSelection>,
    extraction: Arc<Extraction>,
}

impl StagingCompletion {
    fn complete(&self, saved: bool) {
        let mut status = self.staged.status.lock().unwrap();
        if status.outcome.is_some() {
            return;
        }
        status.outcome = Some(saved);
        drop(status);
        self.staged.lifetime.note_activity();
        self.staged.ready.notify_all();
        self.extraction.staging_finished(saved);
    }
}

impl Drop for StagingCompletion {
    fn drop(&mut self) {
        self.complete(false);
    }
}

impl Drop for StagedSelection {
    fn drop(&mut self) {
        if fs::remove_dir_all(&self.directory).is_err() {
            eprintln!("could not remove the desktop drop directory");
        }
    }
}

#[derive(Default)]
struct FileCursor {
    position: u64,
    file: Option<File>,
}

#[implement(IStream)]
struct FileStream {
    cursor: Mutex<FileCursor>,
    staged: Arc<StagedSelection>,
    name: String,
    size: u64,
}

impl ISequentialStream_Impl for FileStream_Impl {
    fn Read(&self, buffer: *mut c_void, count: u32, read: *mut u32) -> HRESULT {
        unsafe { write_if_present(read, 0) };
        if count == 0 {
            return S_OK;
        }
        if buffer.is_null() {
            return E_POINTER;
        }
        let needs_open = {
            let cursor = self.cursor.lock().unwrap();
            if self.size != 0 && cursor.position >= self.size {
                return S_FALSE;
            }
            cursor.file.is_none()
        };
        if needs_open {
            // Wait for staging without holding `cursor` so STA pumping cannot
            // deadlock on a reentrant IStream call.
            let opened = match self.staged.open(&self.name, self.size) {
                Ok(file) => file,
                Err(error) => return error.code(),
            };
            let mut cursor = self.cursor.lock().unwrap();
            if cursor.file.is_none() {
                cursor.file = Some(opened);
            }
        }
        let _io = self.staged.lifetime.begin_io();
        let mut cursor = self.cursor.lock().unwrap();
        let cursor = &mut *cursor;
        // Opening an empty file still verifies that staging succeeded.
        if self.size == 0 || cursor.position >= self.size {
            return S_FALSE;
        }
        let position = cursor.position;
        let Some(file) = cursor.file.as_mut() else {
            return STG_E_READFAULT;
        };
        if file.seek(SeekFrom::Start(position)).is_err() {
            return STG_E_READFAULT;
        }
        // COM's buffer is output-only and may contain uninitialized memory.
        // Read into initialized Rust storage before copying to that buffer.
        let mut chunk = [0u8; 64 * 1024];
        let mut total = 0;
        let readable = (self.size - position).min(u64::from(count)) as u32;
        while total < readable {
            let limit = (readable - total).min(chunk.len() as u32) as usize;
            match file.read(&mut chunk[..limit]) {
                Ok(0) => {
                    cursor.position += u64::from(total);
                    unsafe { write_if_present(read, total) };
                    return STG_E_READFAULT;
                }
                Ok(length) => {
                    unsafe {
                        copy_chunk(&chunk[..length], buffer, total as usize);
                    }
                    total += length as u32;
                    self.staged.lifetime.note_activity();
                }
                Err(_) => {
                    cursor.position += u64::from(total);
                    unsafe { write_if_present(read, total) };
                    return STG_E_READFAULT;
                }
            }
        }
        cursor.position += u64::from(total);
        unsafe { write_if_present(read, total) };
        if total == count { S_OK } else { S_FALSE }
    }

    fn Write(&self, _: *const c_void, _: u32, written: *mut u32) -> HRESULT {
        unsafe { write_if_present(written, 0) };
        STG_E_ACCESSDENIED
    }
}

impl IStream_Impl for FileStream_Impl {
    fn Seek(&self, offset: i64, origin: STREAM_SEEK, position: *mut u64) -> Result<()> {
        self.staged.lifetime.note_activity();
        let mut cursor = self.cursor.lock().unwrap();
        let at = match origin {
            STREAM_SEEK_SET => u64::try_from(offset).ok(),
            STREAM_SEEK_CUR => cursor.position.checked_add_signed(offset),
            STREAM_SEEK_END => self.size.checked_add_signed(offset),
            _ => return Err(STG_E_INVALIDFUNCTION.into()),
        }
        .ok_or(STG_E_SEEKERROR)?;
        cursor.position = at;
        unsafe { write_if_present(position, at) };
        Ok(())
    }

    fn SetSize(&self, _: u64) -> Result<()> {
        Err(STG_E_ACCESSDENIED.into())
    }

    fn CopyTo(
        &self,
        destination: Ref<IStream>,
        count: u64,
        read: *mut u64,
        written: *mut u64,
    ) -> Result<()> {
        let destination = destination.as_ref().ok_or(E_POINTER)?;
        unsafe {
            copy_stream_to(destination, count, read, written, |chunk| {
                let mut got = 0;
                let hr = self.Read(chunk.as_mut_ptr().cast(), chunk.len() as u32, &mut got);
                (hr, got)
            })
        }
    }

    fn Commit(&self, _: &STGC) -> Result<()> {
        Ok(())
    }

    fn Revert(&self) -> Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }

    fn LockRegion(&self, _: u64, _: u64, _: &LOCKTYPE) -> Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }

    fn UnlockRegion(&self, _: u64, _: u64, _: u32) -> Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }

    fn Stat(&self, output: *mut STATSTG, flags: &STATFLAG) -> Result<()> {
        if output.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe { stream_stat(output, *flags, self.size, &self.name) }
    }

    fn Clone(&self) -> Result<IStream> {
        let position = self.cursor.lock().unwrap().position;
        Ok(FileStream {
            cursor: Mutex::new(FileCursor {
                position,
                file: None,
            }),
            staged: self.staged.clone(),
            name: self.name.clone(),
            size: self.size,
        }
        .into())
    }
}

fn read_error(_: std::io::Error) -> windows::core::Error {
    STG_E_READFAULT.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn inactivity_deadline_tracks_bytes_instead_of_selection_age() {
        let start = Instant::now();
        let mut status = StagingStatus {
            last_progress: start,
            ..StagingStatus::new(None)
        };
        let inactivity = Duration::from_secs(120);
        let at = |seconds| start + Duration::from_secs(seconds);
        assert!(status.observe(1024, at(115)));
        assert_eq!(
            status.remaining(at(150), inactivity),
            Duration::from_secs(85)
        );
        assert!(!status.observe(512, at(151)), "a rewind is not progress");
        assert!(
            status.observe(768, at(160)),
            "new bytes after resuming count immediately"
        );
        assert!(
            !status.observe(768, at(220)),
            "a stationary partial cannot renew the deadline"
        );
        assert!(status.remaining(at(280), inactivity).is_zero());
    }

    #[test]
    fn verified_file_is_readable_while_the_rest_of_selection_is_pending() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("staged");
        fs::create_dir(&root).unwrap();
        fs::write(root.join(".miocube-example.partial"), b"unpublished").unwrap();
        fs::write(root.join("ready.txt"), b"ready").unwrap();
        assert_eq!(staged_bytes(&root), Some(16));
        let staged = StagedSelection {
            _reservations: Vec::new(),
            directory: root,
            status: Mutex::new(StagingStatus::new(None)),
            ready: Condvar::new(),
            cancel: CancellationToken::new(),
            lifetime: Arc::new(ApartmentLifetime {
                thread_id: 0,
                stopping: Arc::new(AtomicBool::new(false)),
            }),
        };
        let mut contents = String::new();
        staged
            .open("ready.txt", 5)
            .unwrap()
            .read_to_string(&mut contents)
            .unwrap();
        assert_eq!(contents, "ready");
        assert!(staged.status.lock().unwrap().outcome.is_none());
        staged.cancel.cancel();
        assert_eq!(
            staged.open("pending.txt", 11).unwrap_err().code(),
            STG_E_READFAULT
        );
    }

    #[test]
    fn staged_open_bounds_wait_and_rejects_path_escape() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("staged");
        fs::create_dir(&root).unwrap();
        assert!(safe_staged_path(&root, "ok.txt").is_ok());
        assert!(safe_staged_path(&root, r"tree\nested\ok.txt").is_ok());
        for bad in ["", "../escape.txt", r"a\..\b", r"C:\Windows\win.ini"] {
            assert_eq!(
                safe_staged_path(&root, bad).unwrap_err().code(),
                STG_E_ACCESSDENIED
            );
        }

        let stopping = Arc::new(AtomicBool::new(false));
        let staged = StagedSelection {
            _reservations: Vec::new(),
            directory: root,
            status: Mutex::new(StagingStatus::new(None)),
            ready: Condvar::new(),
            cancel: CancellationToken::new(),
            lifetime: Arc::new(ApartmentLifetime {
                thread_id: 0,
                stopping: stopping.clone(),
            }),
        };

        // Timeout returns STG_E_READFAULT instead of blocking indefinitely.
        assert_eq!(
            staged
                .open_with_timeout("ok.txt", 0, Duration::from_millis(20))
                .unwrap_err()
                .code(),
            STG_E_READFAULT
        );

        // Apartment shutdown unblocks immediately even with a long timeout.
        stopping.store(true, Ordering::Release);
        let started = Instant::now();
        assert_eq!(
            staged
                .open_with_timeout("ok.txt", 0, Duration::from_secs(10))
                .unwrap_err()
                .code(),
            STG_E_READFAULT
        );
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn file_stream_read_preserves_access_denied_and_rejects_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("staged");
        fs::create_dir_all(root.join("nested")).unwrap();
        fs::write(root.join("nested").join("ok.txt"), b"hello-staged").unwrap();
        let outside = dir.path().join("outside.txt");
        fs::write(&outside, b"secret").unwrap();

        let staged = Arc::new(StagedSelection {
            _reservations: Vec::new(),
            directory: root.clone(),
            status: Mutex::new(StagingStatus::new(Some(true))),
            ready: Condvar::new(),
            cancel: CancellationToken::new(),
            lifetime: Arc::new(ApartmentLifetime {
                thread_id: 0,
                stopping: Arc::new(AtomicBool::new(false)),
            }),
        });

        for bad in [
            "",
            "../outside.txt",
            r"nested\..\outside.txt",
            r"C:\Windows\win.ini",
        ] {
            let stream = staged.stream(bad, 16);
            let mut buf = [0u8; 16];
            let mut got = u32::MAX;
            let hr =
                unsafe { stream.Read(buf.as_mut_ptr().cast(), buf.len() as u32, Some(&mut got)) };
            assert_eq!(
                hr, STG_E_ACCESSDENIED,
                "path {bad:?} must preserve STG_E_ACCESSDENIED"
            );
            assert_eq!(got, 0);
        }

        // Valid nested file opens handle-relative and reads cleanly.
        let valid = staged.stream(r"nested\ok.txt", 12);
        let mut buf = [0u8; 12];
        let mut got = 0u32;
        let hr = unsafe { valid.Read(buf.as_mut_ptr().cast(), buf.len() as u32, Some(&mut got)) };
        assert_eq!(hr, S_OK);
        assert_eq!(&buf[..got as usize], b"hello-staged");
        drop(valid);

        // Directory at leaf is rejected as not a regular file.
        assert_eq!(
            open_staged_file(&root, &["nested"]).unwrap_err().code(),
            STG_E_READFAULT
        );

        // When the host permits creating symlinks, reparse points inside staging
        // are rejected with STG_E_ACCESSDENIED without following their target.
        let link = root.join("link.txt");
        if std::os::windows::fs::symlink_file(&outside, &link).is_ok() {
            assert_eq!(
                open_staged_file(&root, &["link.txt"]).unwrap_err().code(),
                STG_E_ACCESSDENIED
            );
            let link_stream = staged.stream("link.txt", 6);
            let mut link_buf = [0u8; 6];
            let mut link_got = u32::MAX;
            let link_hr = unsafe {
                link_stream.Read(
                    link_buf.as_mut_ptr().cast(),
                    link_buf.len() as u32,
                    Some(&mut link_got),
                )
            };
            assert_eq!(link_hr, STG_E_ACCESSDENIED);
            assert_eq!(link_got, 0);
        }
    }

    #[test]
    fn file_stream_read_refreshes_apartment_activity_heartbeat() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("staged");
        fs::create_dir(&root).unwrap();
        let payload = [0x5Au8; 64];
        fs::write(root.join("large.bin"), payload).unwrap();

        let tid = unsafe { GetCurrentThreadId() };
        let stopping = Arc::new(AtomicBool::new(false));
        let (state, _exit_guard) = super::super::register_apartment(tid, &stopping);

        let staged = Arc::new(StagedSelection {
            _reservations: Vec::new(),
            directory: root,
            status: Mutex::new(StagingStatus::new(Some(true))),
            ready: Condvar::new(),
            cancel: CancellationToken::new(),
            lifetime: Arc::new(ApartmentLifetime {
                thread_id: tid,
                stopping: stopping.clone(),
            }),
        });
        let stream = staged.stream("large.bin", payload.len() as u64);
        let before = state.last_progress_at();
        std::thread::sleep(Duration::from_millis(5));

        let mut buf = [0u8; 64];
        let mut got = 0u32;
        let hr = unsafe { stream.Read(buf.as_mut_ptr().cast(), buf.len() as u32, Some(&mut got)) };
        assert_eq!(hr, S_OK);
        assert_eq!(&buf[..got as usize], &payload);

        let after = state.last_progress_at();
        assert!(
            after > before,
            "FileStream::Read must advance progress timestamp"
        );
        let since_progress = Instant::now().saturating_duration_since(after);
        assert!(!super::super::post_drop_timed_out(
            since_progress,
            since_progress,
            true,
            state.has_active_io(),
        ));
        drop(stream);
        drop(staged);
    }
}

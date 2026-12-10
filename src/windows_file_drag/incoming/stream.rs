use super::{ApartmentLifetime, STAGE_WAIT_TIMEOUT, SaveDrop};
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

pub(super) struct StagedSelection {
    directory: PathBuf,
    result: Mutex<Option<bool>>,
    ready: Condvar,
    _lifetime: Arc<ApartmentLifetime>,
}

impl StagedSelection {
    pub(super) fn receive(
        save: SaveDrop,
        lifetime: Arc<ApartmentLifetime>,
        executor: &tokio::runtime::Handle,
    ) -> std::result::Result<Arc<Self>, ClientError> {
        let directory = std::env::temp_dir().join(format!(
            "MioCube-Drop-{}",
            hex::encode(rand::random::<[u8; 16]>())
        ));
        fs::create_dir(&directory)?;
        lifetime.note_activity();
        let staged = Arc::new(Self {
            directory,
            result: Mutex::new(None),
            ready: Condvar::new(),
            _lifetime: lifetime,
        });
        let result = save(staged.directory.clone())?;
        let running = StagingCompletion(staged.clone());
        executor.spawn(async move {
            running.complete(matches!(result.await, Ok(Ok(()))));
        });
        Ok(staged)
    }

    pub(super) fn stream(self: &Arc<Self>, name: &str, size: u64) -> IStream {
        self._lifetime.note_activity();
        FileStream {
            cursor: Mutex::new(FileCursor::default()),
            staged: self.clone(),
            name: name.to_owned(),
            size,
        }
        .into()
    }

    fn wait_for_staging(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let on_sta = self._lifetime.thread_id != 0
            && unsafe { GetCurrentThreadId() } == self._lifetime.thread_id;
        loop {
            {
                let guard = self.result.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(saved) = *guard {
                    return saved;
                }
                if self._lifetime.stopping.load(Ordering::Acquire) {
                    return false;
                }
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    return false;
                };
                let (next_guard, _) = self
                    .ready
                    .wait_timeout(guard, remaining.min(STAGE_WAIT_SLICE))
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(saved) = *next_guard {
                    return saved;
                }
            }
            if on_sta {
                let mut message = MSG::default();
                unsafe {
                    while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                        if message.message == WM_QUIT {
                            self._lifetime.stopping.store(true, Ordering::Release);
                            return false;
                        }
                        let _ = TranslateMessage(&message);
                        DispatchMessageW(&message);
                    }
                }
            }
        }
    }

    fn open(&self, name: &str) -> Result<File> {
        self.open_with_timeout(name, STAGE_WAIT_TIMEOUT)
    }

    fn open_with_timeout(&self, name: &str, timeout: Duration) -> Result<File> {
        let parts = safe_staged_components(name)?;
        self._lifetime.note_activity();
        if !self.wait_for_staging(timeout) {
            return Err(STG_E_READFAULT.into());
        }
        let _io = self._lifetime.begin_io();
        open_staged_file(&self.directory, &parts)
    }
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

fn open_staged_file(root: &Path, parts: &[&str]) -> Result<File> {
    let Some((leaf, dirs)) = parts.split_last() else {
        return Err(STG_E_ACCESSDENIED.into());
    };
    let mut handle = open_staged_root(root)?;
    for dir in dirs {
        handle = tree_fs::open_child(&handle, dir).map_err(read_error)?;
        let metadata = handle.metadata().map_err(read_error)?;
        check_staged_object(&metadata)?;
        if !metadata.is_dir() {
            return Err(STG_E_READFAULT.into());
        }
    }
    let file = tree_fs::open_child(&handle, leaf).map_err(read_error)?;
    let metadata = file.metadata().map_err(read_error)?;
    check_staged_object(&metadata)?;
    if !metadata.is_file() {
        return Err(STG_E_READFAULT.into());
    }
    Ok(file)
}

// Release synchronous COM readers even if runtime shutdown drops the job.
struct StagingCompletion(Arc<StagedSelection>);

impl StagingCompletion {
    fn complete(self, saved: bool) {
        *self.0.result.lock().unwrap() = Some(saved);
        self.0._lifetime.note_activity();
        self.0.ready.notify_all();
    }
}

impl Drop for StagingCompletion {
    fn drop(&mut self) {
        let mut result = self.0.result.lock().unwrap();
        if result.is_none() {
            *result = Some(false);
            self.0._lifetime.note_activity();
            self.0.ready.notify_all();
        }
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
            let opened = match self.staged.open(&self.name) {
                Ok(file) => file,
                Err(error) => return error.code(),
            };
            let mut cursor = self.cursor.lock().unwrap();
            if cursor.file.is_none() {
                cursor.file = Some(opened);
            }
        }
        let _io = self.staged._lifetime.begin_io();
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
        while total < count {
            let limit = (count - total).min(chunk.len() as u32) as usize;
            match file.read(&mut chunk[..limit]) {
                Ok(0) => break,
                Ok(length) => {
                    unsafe {
                        copy_chunk(&chunk[..length], buffer, total as usize);
                    }
                    total += length as u32;
                    self.staged._lifetime.note_activity();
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
        self.staged._lifetime.note_activity();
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
            directory: root,
            result: Mutex::new(None),
            ready: Condvar::new(),
            _lifetime: Arc::new(ApartmentLifetime {
                thread_id: 0,
                stopping: stopping.clone(),
            }),
        };

        // Timeout returns STG_E_READFAULT instead of blocking indefinitely.
        assert_eq!(
            staged
                .open_with_timeout("ok.txt", Duration::from_millis(20))
                .unwrap_err()
                .code(),
            STG_E_READFAULT
        );

        // Apartment shutdown unblocks immediately even with a long timeout.
        stopping.store(true, Ordering::Release);
        let started = Instant::now();
        assert_eq!(
            staged
                .open_with_timeout("ok.txt", Duration::from_secs(10))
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
            directory: root.clone(),
            result: Mutex::new(Some(true)),
            ready: Condvar::new(),
            _lifetime: Arc::new(ApartmentLifetime {
                thread_id: 0,
                stopping: Arc::new(AtomicBool::new(false)),
            }),
        });

        for bad in ["", "../outside.txt", r"nested\..\outside.txt", r"C:\Windows\win.ini"] {
            let stream = staged.stream(bad, 16);
            let mut buf = [0u8; 16];
            let mut got = u32::MAX;
            let hr = unsafe {
                stream.Read(buf.as_mut_ptr().cast(), buf.len() as u32, Some(&mut got))
            };
            assert_eq!(hr, STG_E_ACCESSDENIED, "path {bad:?} must preserve STG_E_ACCESSDENIED");
            assert_eq!(got, 0);
        }

        // Valid nested file opens handle-relative and reads cleanly.
        let valid = staged.stream(r"nested\ok.txt", 12);
        let mut buf = [0u8; 12];
        let mut got = 0u32;
        let hr = unsafe {
            valid.Read(buf.as_mut_ptr().cast(), buf.len() as u32, Some(&mut got))
        };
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
            directory: root,
            result: Mutex::new(Some(true)),
            ready: Condvar::new(),
            _lifetime: Arc::new(ApartmentLifetime {
                thread_id: tid,
                stopping: stopping.clone(),
            }),
        });
        let stream = staged.stream("large.bin", payload.len() as u64);
        let before = state.last_progress_at();
        std::thread::sleep(Duration::from_millis(5));

        let mut buf = [0u8; 64];
        let mut got = 0u32;
        let hr = unsafe {
            stream.Read(buf.as_mut_ptr().cast(), buf.len() as u32, Some(&mut got))
        };
        assert_eq!(hr, S_OK);
        assert_eq!(&buf[..got as usize], &payload);

        let after = state.last_progress_at();
        assert!(after > before, "FileStream::Read must advance progress timestamp");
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

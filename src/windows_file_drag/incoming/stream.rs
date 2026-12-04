use super::{ApartmentLifetime, SaveDrop};
use crate::{
    native_client::ClientError,
    windows_clipboard_com::{copy_chunk, copy_stream_to, stream_stat, write_if_present},
};
use std::{
    ffi::c_void,
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::PathBuf,
    sync::{Arc, Condvar, Mutex},
};
use windows::{
    Win32::{
        Foundation::{
            E_POINTER, S_FALSE, S_OK, STG_E_ACCESSDENIED, STG_E_INVALIDFUNCTION, STG_E_READFAULT,
            STG_E_SEEKERROR,
        },
        System::Com::{
            ISequentialStream_Impl, IStream, IStream_Impl, LOCKTYPE, STATFLAG, STATSTG, STGC,
            STREAM_SEEK, STREAM_SEEK_CUR, STREAM_SEEK_END, STREAM_SEEK_SET,
        },
    },
    core::{HRESULT, Ref, Result, implement},
};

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
        FileStream {
            cursor: Mutex::new(FileCursor::default()),
            staged: self.clone(),
            name: name.to_owned(),
            size,
        }
        .into()
    }

    fn open(&self, name: &str) -> Result<File> {
        let ready = self
            .ready
            .wait_while(self.result.lock().unwrap(), |saved| saved.is_none())
            .unwrap();
        if *ready != Some(true) {
            return Err(STG_E_READFAULT.into());
        }
        File::open(self.directory.join(name)).map_err(read_error)
    }
}

// Release synchronous COM readers even if runtime shutdown drops the job.
struct StagingCompletion(Arc<StagedSelection>);

impl StagingCompletion {
    fn complete(self, saved: bool) {
        *self.0.result.lock().unwrap() = Some(saved);
        self.0.ready.notify_all();
    }
}

impl Drop for StagingCompletion {
    fn drop(&mut self) {
        let mut result = self.0.result.lock().unwrap();
        if result.is_none() {
            *result = Some(false);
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
        let mut cursor = self.cursor.lock().unwrap();
        if self.size != 0 && cursor.position >= self.size {
            return S_FALSE;
        }
        let position = cursor.position;
        let file = match &mut cursor.file {
            Some(file) => file,
            slot @ None => match self.staged.open(&self.name) {
                Ok(file) => slot.insert(file),
                Err(_) => return STG_E_READFAULT,
            },
        };
        // Opening an empty file still verifies that staging succeeded.
        if self.size == 0 {
            return S_FALSE;
        }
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

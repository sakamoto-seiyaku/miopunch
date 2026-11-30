use super::{ApartmentLifetime, SaveDrop};
use crate::native_client::ClientError;
use std::{
    ffi::c_void,
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::PathBuf,
    sync::{Arc, Mutex},
};
use windows::{
    Win32::{
        Foundation::{
            E_OUTOFMEMORY, E_POINTER, S_FALSE, S_OK, STG_E_ACCESSDENIED, STG_E_INVALIDFUNCTION,
            STG_E_MEDIUMFULL, STG_E_READFAULT, STG_E_SEEKERROR,
        },
        System::Com::{
            CoTaskMemAlloc, ISequentialStream_Impl, IStream, IStream_Impl, LOCKTYPE, STATFLAG,
            STATFLAG_NONAME, STATSTG, STGC, STGM_READ, STGTY_STREAM, STREAM_SEEK, STREAM_SEEK_CUR,
            STREAM_SEEK_END, STREAM_SEEK_SET,
        },
    },
    core::{HRESULT, PWSTR, Ref, Result, implement},
};

pub(super) struct StagedFile {
    directory: PathBuf,
    path: PathBuf,
    name: String,
    _lifetime: Arc<ApartmentLifetime>,
}

impl StagedFile {
    pub(super) fn receive(
        name: &str,
        save: SaveDrop,
        lifetime: Arc<ApartmentLifetime>,
    ) -> std::result::Result<Arc<Self>, ClientError> {
        let directory = std::env::temp_dir().join(format!(
            "MioCube-Drop-{}",
            hex::encode(rand::random::<[u8; 16]>())
        ));
        fs::create_dir(&directory)?;
        let staged = Arc::new(Self {
            path: directory.join(name),
            directory,
            name: name.to_owned(),
            _lifetime: lifetime,
        });
        // The OLE STA can wait here for a synchronous target. Files runs
        // independently, and its receipt means the verified file is visible.
        save(staged.directory.clone())?
            .blocking_recv()
            .map_err(|_| "desktop drop result missing")??;
        Ok(staged)
    }

    pub(super) fn stream(self: &Arc<Self>) -> Result<IStream> {
        let file = File::open(&self.path).map_err(read_error)?;
        Ok(FileStream {
            file: Mutex::new(file),
            staged: self.clone(),
        }
        .into())
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.directory) {
            eprintln!("could not remove the desktop drop directory: {error}");
        }
    }
}

#[implement(IStream)]
struct FileStream {
    file: Mutex<File>,
    staged: Arc<StagedFile>,
}

impl ISequentialStream_Impl for FileStream_Impl {
    fn Read(&self, buffer: *mut c_void, count: u32, read: *mut u32) -> HRESULT {
        write_if_present(read, 0);
        if count == 0 {
            return S_OK;
        }
        if buffer.is_null() {
            return E_POINTER;
        }
        let mut file = self.file.lock().unwrap();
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
                        core::ptr::copy_nonoverlapping(
                            chunk.as_ptr(),
                            buffer.cast::<u8>().add(total as usize),
                            length,
                        );
                    }
                    total += length as u32;
                }
                Err(_) => {
                    write_if_present(read, total);
                    return STG_E_READFAULT;
                }
            }
        }
        write_if_present(read, total);
        if total == count { S_OK } else { S_FALSE }
    }

    fn Write(&self, _: *const c_void, _: u32, written: *mut u32) -> HRESULT {
        write_if_present(written, 0);
        STG_E_ACCESSDENIED
    }
}

impl IStream_Impl for FileStream_Impl {
    fn Seek(&self, offset: i64, origin: STREAM_SEEK, position: *mut u64) -> Result<()> {
        let from = match origin {
            STREAM_SEEK_SET => SeekFrom::Start(u64::try_from(offset).map_err(|_| STG_E_SEEKERROR)?),
            STREAM_SEEK_CUR => SeekFrom::Current(offset),
            STREAM_SEEK_END => SeekFrom::End(offset),
            _ => return Err(STG_E_INVALIDFUNCTION.into()),
        };
        let at = self
            .file
            .lock()
            .unwrap()
            .seek(from)
            .map_err(|error| windows::core::Error::new(STG_E_SEEKERROR, error.to_string()))?;
        write_if_present(position, at);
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
        write_if_present(read, 0);
        write_if_present(written, 0);
        let destination = destination.as_ref().ok_or(E_POINTER)?;
        let mut chunk = [0u8; 64 * 1024];
        let mut total_read = 0;
        let mut total_written = 0;
        while total_read < count {
            let limit = (count - total_read).min(chunk.len() as u64) as usize;
            let length = self
                .file
                .lock()
                .unwrap()
                .read(&mut chunk[..limit])
                .map_err(read_error)?;
            if length == 0 {
                break;
            }
            total_read += length as u64;
            write_if_present(read, total_read);
            let mut copied = 0;
            let result = unsafe {
                destination.Write(chunk.as_ptr().cast(), length as u32, Some(&mut copied))
            };
            total_written += u64::from(copied);
            write_if_present(written, total_written);
            result.ok()?;
            if copied as usize != length {
                return Err(STG_E_MEDIUMFULL.into());
            }
        }
        Ok(())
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
        let size = self
            .file
            .lock()
            .unwrap()
            .metadata()
            .map_err(read_error)?
            .len();
        let name = if *flags == STATFLAG_NONAME {
            PWSTR::null()
        } else {
            let name: Vec<u16> = self.staged.name.encode_utf16().chain([0]).collect();
            let ptr = unsafe { CoTaskMemAlloc(size_of_val(name.as_slice())) }.cast::<u16>();
            if ptr.is_null() {
                return Err(E_OUTOFMEMORY.into());
            }
            unsafe { core::ptr::copy_nonoverlapping(name.as_ptr(), ptr, name.len()) };
            PWSTR(ptr)
        };
        unsafe {
            output.write(STATSTG {
                pwcsName: name,
                r#type: STGTY_STREAM.0 as u32,
                cbSize: size,
                grfMode: STGM_READ,
                ..Default::default()
            });
        }
        Ok(())
    }

    fn Clone(&self) -> Result<IStream> {
        let at = self
            .file
            .lock()
            .unwrap()
            .stream_position()
            .map_err(read_error)?;
        let mut file = File::open(&self.staged.path).map_err(read_error)?;
        file.seek(SeekFrom::Start(at)).map_err(read_error)?;
        Ok(FileStream {
            file: Mutex::new(file),
            staged: self.staged.clone(),
        }
        .into())
    }
}

fn write_if_present<T>(pointer: *mut T, value: T) {
    if !pointer.is_null() {
        unsafe { pointer.write(value) };
    }
}

fn read_error(error: std::io::Error) -> windows::core::Error {
    windows::core::Error::new(STG_E_READFAULT, error.to_string())
}

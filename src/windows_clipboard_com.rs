//! Shared Windows Shell data-object and read-only stream conventions.
use crate::clipboard::warn_file_failure;
use std::ffi::c_void;
use windows::{
    Win32::{
        Foundation::{
            DV_E_DVASPECT, DV_E_DVTARGETDEVICE, DV_E_TYMED, E_OUTOFMEMORY, E_POINTER, S_FALSE,
            STG_E_MEDIUMFULL,
        },
        System::{
            Com::{
                CoTaskMemAlloc, DVASPECT_CONTENT, FORMATETC, IStream, STATFLAG, STATFLAG_NONAME,
                STATSTG, STGM_READ, STGMEDIUM, STGMEDIUM_0, STGTY_STREAM, TYMED_HGLOBAL,
            },
            DataExchange::RegisterClipboardFormatW,
            Memory::{GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalUnlock},
            Ole::ReleaseStgMedium,
        },
        UI::Shell::{
            FD_ATTRIBUTES, FD_FILESIZE, FD_PROGRESSUI, FD_UNICODE, FILEDESCRIPTORW,
            FILEGROUPDESCRIPTORW,
        },
    },
    core::{HRESULT, PCWSTR, PWSTR, Result},
};

pub(crate) fn register(name: PCWSTR) -> Result<u16> {
    let id = unsafe { RegisterClipboardFormatW(name) };
    if id == 0 {
        return Err(windows::core::Error::from_thread());
    }
    Ok(id as u16)
}

pub(crate) fn shell_text(text: &str) -> [u16; 260] {
    let mut value = [0; 260];
    let mut at = 0;
    for ch in text.chars() {
        let end = at + ch.len_utf16();
        if end >= value.len() {
            break;
        }
        ch.encode_utf16(&mut value[at..end]);
        at = end;
    }
    value
}

pub(crate) fn file_descriptor(path: &str, directory: bool, size: u64) -> FILEDESCRIPTORW {
    let mut value = FILEDESCRIPTORW {
        dwFlags: (FD_ATTRIBUTES.0 | FD_PROGRESSUI.0 | FD_UNICODE.0) as u32,
        dwFileAttributes: if directory { 0x10 } else { 0x80 },
        cFileName: shell_text(path),
        ..Default::default()
    };
    if !directory {
        value.dwFlags |= FD_FILESIZE.0 as u32;
        value.nFileSizeHigh = (size >> 32) as u32;
        value.nFileSizeLow = size as u32;
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_file_descriptors_request_explorer_copy_progress() {
        for directory in [false, true] {
            let descriptor = file_descriptor("example", directory, 0x1_0000_0002);
            assert_ne!(descriptor.dwFlags & FD_PROGRESSUI.0 as u32, 0);
            assert_eq!(descriptor.dwFlags & FD_FILESIZE.0 as u32 != 0, !directory);
        }
    }
}

pub(crate) fn validate_format(format: &FORMATETC, tymed: u32) -> Result<()> {
    if !format.ptd.is_null() {
        return Err(DV_E_DVTARGETDEVICE.into());
    }
    if format.dwAspect != DVASPECT_CONTENT.0 {
        return Err(DV_E_DVASPECT.into());
    }
    if format.tymed & tymed == 0 {
        return Err(DV_E_TYMED.into());
    }
    Ok(())
}

pub(crate) fn descriptor_medium(descriptors: &[FILEDESCRIPTORW]) -> Result<STGMEDIUM> {
    let offset = std::mem::offset_of!(FILEGROUPDESCRIPTORW, fgd);
    let bytes = size_of_val(descriptors);
    global_medium(offset + bytes, |ptr| unsafe {
        ptr.cast::<u32>().write_unaligned(descriptors.len() as u32);
        std::ptr::copy_nonoverlapping(descriptors.as_ptr().cast::<u8>(), ptr.add(offset), bytes);
    })
}

pub(crate) fn fixed_medium<T: Copy>(value: T) -> Result<STGMEDIUM> {
    global_medium(size_of::<T>(), |ptr| unsafe {
        ptr.cast::<T>().write_unaligned(value)
    })
}

fn global_medium(size: usize, initialize: impl FnOnce(*mut u8)) -> Result<STGMEDIUM> {
    unsafe {
        let memory = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, size)?;
        let mut medium = STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: STGMEDIUM_0 { hGlobal: memory },
            ..Default::default()
        };
        let ptr = GlobalLock(memory).cast::<u8>();
        if ptr.is_null() {
            ReleaseStgMedium(&mut medium);
            return Err(E_OUTOFMEMORY.into());
        }
        initialize(ptr);
        let _ = GlobalUnlock(memory);
        Ok(medium)
    }
}

/// The destination must be valid for writes of the chunk at the given offset.
/// COM's output may be uninitialized, so do not make a Rust slice over it.
pub(crate) unsafe fn copy_chunk(chunk: &[u8], output: *mut c_void, offset: usize) {
    unsafe {
        std::ptr::copy_nonoverlapping(chunk.as_ptr(), output.cast::<u8>().add(offset), chunk.len());
    }
}

/// A non-null pointer must be a writable COM output.
pub(crate) unsafe fn write_if_present<T>(output: *mut T, value: T) {
    if !output.is_null() {
        unsafe { output.write(value) };
    }
}

/// A non-null output must be writable and owned by the COM caller.
pub(crate) unsafe fn stream_stat(
    output: *mut STATSTG,
    flags: STATFLAG,
    size: u64,
    name: &str,
) -> Result<()> {
    if output.is_null() {
        return Err(E_POINTER.into());
    }
    let name = if flags == STATFLAG_NONAME {
        PWSTR::null()
    } else {
        let name: Vec<_> = name.encode_utf16().chain([0]).collect();
        let pointer = unsafe { CoTaskMemAlloc(size_of_val(name.as_slice())) }.cast::<u16>();
        if pointer.is_null() {
            return Err(E_OUTOFMEMORY.into());
        }
        unsafe { std::ptr::copy_nonoverlapping(name.as_ptr(), pointer, name.len()) };
        PWSTR(pointer)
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

/// Non-null counters must be writable COM outputs.
pub(crate) unsafe fn copy_stream_to(
    destination: &IStream,
    count: u64,
    read: *mut u64,
    written: *mut u64,
    mut read_chunk: impl FnMut(&mut [u8]) -> (HRESULT, u32),
) -> Result<()> {
    unsafe {
        write_if_present(read, 0);
        write_if_present(written, 0);
    }
    let mut buf = vec![0u8; 256 * 1024];
    let mut total_read = 0;
    let mut total_written = 0;
    while total_read < count {
        let limit = (count - total_read).min(buf.len() as u64) as usize;
        let (hr, got) = read_chunk(&mut buf[..limit]);
        total_read += u64::from(got);
        unsafe { write_if_present(read, total_read) };
        hr.ok()?;
        if got == 0 {
            break;
        }
        let mut put = 0;
        let result = unsafe { destination.Write(buf.as_ptr().cast(), got, Some(&mut put)) };
        total_written += u64::from(put);
        unsafe { write_if_present(written, total_written) };
        result.ok()?;
        if put != got {
            return Err(STG_E_MEDIUMFULL.into());
        }
        if hr == S_FALSE {
            break;
        }
    }
    Ok(())
}

/// Synchronously waits for network work from an OLE callback without stopping
/// the STA's COM modal loop. The task only owns Send data, never COM pointers.
pub(crate) fn wait_pumping<T: Send + 'static>(
    runtime: &tokio::runtime::Handle,
    deadline: std::time::Instant,
    work: impl std::future::Future<Output = T> + Send + 'static,
) -> Result<T> {
    use std::{
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        sync::{Arc, mpsc},
    };
    use windows::Win32::{Foundation::HANDLE, System::Com::CoWaitForMultipleHandles};
    use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent};

    let raw = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
    if raw.is_null() {
        let error = windows::core::Error::from_thread();
        warn_file_failure!(
            "wait_pumping",
            variant = "create_event",
            hresult = error.code().0 as u32
        );
        return Err(error);
    }
    let event = Arc::new(unsafe { OwnedHandle::from_raw_handle(raw) });
    let signal = event.clone();
    let (sender, receiver) = mpsc::sync_channel(1);
    let task = runtime.spawn(async move {
        let value = work.await;
        let _ = sender.send(value);
        unsafe { SetEvent(signal.as_raw_handle()) };
    });
    let milliseconds = deadline
        .saturating_duration_since(std::time::Instant::now())
        .as_millis()
        .min(u128::from(u32::MAX - 1)) as u32;
    if let Err(error) = unsafe { CoWaitForMultipleHandles(0, milliseconds, &[HANDLE(raw)]) } {
        task.abort();
        warn_file_failure!(
            "wait_pumping",
            variant = "co_wait",
            hresult = error.code().0 as u32
        );
        return Err(error);
    }
    receiver.try_recv().map_err(|error| {
        let variant = match error {
            mpsc::TryRecvError::Empty => "empty",
            mpsc::TryRecvError::Disconnected => "disconnected",
        };
        let hresult = windows::Win32::Foundation::STG_E_READFAULT;
        warn_file_failure!(
            "wait_pumping",
            variant = variant,
            hresult = hresult.0 as u32
        );
        windows::core::Error::from(hresult)
    })
}

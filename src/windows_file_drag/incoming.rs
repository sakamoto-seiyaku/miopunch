use super::{Apartment, explorer};
use crate::{desktop_input::Point, native_client::ClientError, native_file_transfer::DragFile};
use std::{path::PathBuf, sync::mpsc, thread, time::Duration};
use tokio_util::sync::CancellationToken;
use windows::{
    Win32::{
        Foundation::{
            DRAGDROP_S_CANCEL, DRAGDROP_S_USEDEFAULTCURSORS, E_OUTOFMEMORY, LPARAM, S_OK, WPARAM,
        },
        System::{
            Com::{
                DVASPECT_CONTENT, FORMATETC, IDataObject, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL,
            },
            DataExchange::RegisterClipboardFormatW,
            Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock},
            Ole::{DROPEFFECT, DROPEFFECT_COPY, IDropSource, IDropSource_Impl, ReleaseStgMedium},
            SystemServices::MODIFIERKEYS_FLAGS,
            Threading::GetCurrentThreadId,
        },
        UI::{
            Shell::{
                CFSTR_FILEDESCRIPTORW, FD_ATTRIBUTES, FD_FILESIZE, FILEDESCRIPTORW,
                FILEGROUPDESCRIPTORW, SHCreateDataObject,
            },
            WindowsAndMessaging::{PostThreadMessageW, WM_MOUSEMOVE},
        },
    },
    core::{BOOL, HRESULT, Result, implement},
};

pub(crate) struct Incoming {
    file: DragFile,
    cancel: CancellationToken,
    thread_id: u32,
}
impl Incoming {
    pub(crate) fn start(file: DragFile, focus: CancellationToken) -> Result<Self> {
        let cancel = focus.child_token();
        let state = cancel.clone();
        let descriptor = file.clone();
        let (ready, start) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("miocube-explorer-drag".into())
            .spawn(move || {
                let setup = (|| -> Result<_> {
                    let apartment = Apartment::open()?;
                    let data = descriptor_object(&descriptor)?;
                    Ok((apartment, data))
                })();
                let (_apartment, data) = match setup {
                    Ok(state) => state,
                    Err(err) => {
                        let _ = ready.send(Err(err));
                        return;
                    }
                };
                let source: IDropSource = Source {
                    cancel: state.clone(),
                }
                .into();
                if ready.send(Ok(unsafe { GetCurrentThreadId() })).is_err() {
                    return;
                }
                unsafe {
                    let _ = windows::Win32::UI::Shell::SHDoDragDrop(
                        None,
                        &data,
                        &source,
                        DROPEFFECT_COPY,
                    );
                }
                state.cancel();
            })
            .map_err(|e| {
                windows::core::Error::new(windows::Win32::Foundation::E_FAIL, e.to_string())
            })?;
        let thread_id = start.recv_timeout(Duration::from_secs(4)).map_err(|_| {
            windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL)
        })??;
        Ok(Self {
            file,
            cancel,
            thread_id,
        })
    }

    pub(crate) fn release(
        &self,
        point: Point,
    ) -> std::result::Result<Option<(DragFile, PathBuf)>, ClientError> {
        if self.cancel.is_cancelled() {
            return Ok(None);
        }
        let _dpi = crate::windows_desktop_input::PhysicalPixels::enter()?;
        let _apartment = Apartment::open()?;
        let directory = explorer::folder_at(point)?;
        Ok(directory.map(|path| (self.file.clone(), path)))
    }
}
impl Drop for Incoming {
    fn drop(&mut self) {
        self.cancel.cancel();
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_MOUSEMOVE, WPARAM(0), LPARAM(0));
        }
    }
}

#[implement(IDropSource)]
struct Source {
    cancel: CancellationToken,
}
impl IDropSource_Impl for Source_Impl {
    fn QueryContinueDrag(&self, escape: BOOL, _: MODIFIERKEYS_FLAGS) -> HRESULT {
        if escape.as_bool() || self.cancel.is_cancelled() {
            DRAGDROP_S_CANCEL
        } else {
            S_OK
        }
    }
    fn GiveFeedback(&self, _: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

/// The hover data object carries only the name and size. The Files task is the
/// single writer once the physical release selects a filesystem destination.
fn descriptor_object(file: &DragFile) -> Result<IDataObject> {
    let mut name = [0u16; 260];
    for (dst, src) in name.iter_mut().zip(file.name.encode_utf16()) {
        *dst = src
    }
    let group = FILEGROUPDESCRIPTORW {
        cItems: 1,
        fgd: [FILEDESCRIPTORW {
            dwFlags: (FD_ATTRIBUTES.0 | FD_FILESIZE.0) as u32,
            dwFileAttributes: 0x80,
            nFileSizeHigh: (file.size >> 32) as u32,
            nFileSizeLow: file.size as u32,
            cFileName: name,
            ..Default::default()
        }],
    };
    unsafe {
        let data: IDataObject = SHCreateDataObject(None, None, None)?;
        set_medium(&data, CFSTR_FILEDESCRIPTORW, group)?;
        use windows::Win32::UI::Shell::{CFSTR_DROPDESCRIPTION, DROPDESCRIPTION, DROPIMAGE_COPY};
        let mut message = [0; 260];
        for (dst, src) in message.iter_mut().zip("复制 %1".encode_utf16()) {
            *dst = src
        }
        set_medium(
            &data,
            CFSTR_DROPDESCRIPTION,
            DROPDESCRIPTION {
                r#type: DROPIMAGE_COPY,
                szMessage: message,
                szInsert: name,
            },
        )?;
        Ok(data)
    }
}

fn set_medium<T: Copy>(
    data: &IDataObject,
    format_name: windows::core::PCWSTR,
    value: T,
) -> Result<()> {
    unsafe {
        let id = RegisterClipboardFormatW(format_name);
        if id == 0 {
            return Err(windows::core::Error::from_thread());
        }
        let mem = GlobalAlloc(GMEM_MOVEABLE, size_of::<T>())?;
        let mut medium = STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: STGMEDIUM_0 { hGlobal: mem },
            ..Default::default()
        };
        let ptr = GlobalLock(mem).cast::<T>();
        if ptr.is_null() {
            ReleaseStgMedium(&mut medium);
            return Err(E_OUTOFMEMORY.into());
        }
        ptr.write_unaligned(value);
        let _ = GlobalUnlock(mem);
        let format = FORMATETC {
            cfFormat: id as u16,
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
            ..Default::default()
        };
        if let Err(error) = data.SetData(&format, &medium, true) {
            ReleaseStgMedium(&mut medium);
            return Err(error);
        }
        Ok(())
    }
}

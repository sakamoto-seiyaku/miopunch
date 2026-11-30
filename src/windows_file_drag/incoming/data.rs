use super::{ApartmentLifetime, SaveDrop, stream::StagedFile};
use crate::native_file_transfer::{DragFile, DragSelection};
use std::{
    mem::ManuallyDrop,
    sync::{Arc, Mutex, OnceLock},
};
use windows::{
    Win32::{
        Foundation::{
            DATA_S_SAMEFORMATETC, DV_E_DVASPECT, DV_E_DVTARGETDEVICE, DV_E_FORMATETC, DV_E_LINDEX,
            DV_E_TYMED, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, OLE_E_ADVISENOTSUPPORTED, S_OK,
            STG_E_ACCESSDENIED, STG_E_READFAULT,
        },
        System::{
            Com::{
                DATADIR_GET, DVASPECT_CONTENT, FORMATETC, IAdviseSink, IBindCtx, IDataObject,
                IDataObject_Impl, IEnumFORMATETC, IEnumSTATDATA, STGMEDIUM, STGMEDIUM_0,
                TYMED_HGLOBAL, TYMED_ISTREAM,
            },
            DataExchange::RegisterClipboardFormatW,
            Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
            Ole::{DROPEFFECT_COPY, ReleaseStgMedium},
        },
        UI::Shell::{
            CFSTR_DROPDESCRIPTION, CFSTR_FILECONTENTS, CFSTR_FILEDESCRIPTORW, CFSTR_INDRAGLOOP,
            CFSTR_LOGICALPERFORMEDDROPEFFECT, CFSTR_PASTESUCCEEDED, CFSTR_PERFORMEDDROPEFFECT,
            CFSTR_PREFERREDDROPEFFECT, DROPDESCRIPTION, DROPIMAGE_COPY, FD_ATTRIBUTES, FD_FILESIZE,
            FD_UNICODE, FILEDESCRIPTORW, FILEGROUPDESCRIPTORW, IDataObjectAsyncCapability,
            IDataObjectAsyncCapability_Impl, SHCreateStdEnumFmtEtc,
        },
    },
    core::{BOOL, HRESULT, PCWSTR, Ref, Result, implement},
};

#[derive(Clone, Copy, Default, PartialEq)]
enum Phase {
    #[default]
    Hover,
    Dropping,
    Accepted,
    Closed,
}

#[derive(Default)]
struct Activity {
    phase: Phase,
    asynchronous: bool,
    claim: Option<Box<dyn FnOnce() -> tokio_util::sync::DropGuard + Send>>,
    holder: Option<tokio_util::sync::DropGuard>,
}

#[derive(Default)]
pub(super) struct Extraction(Mutex<Activity>);

impl Extraction {
    pub(super) fn for_release(
        claim: Box<dyn FnOnce() -> tokio_util::sync::DropGuard + Send>,
    ) -> Self {
        Self(Mutex::new(Activity {
            claim: Some(claim),
            ..Activity::default()
        }))
    }
    pub(super) fn begin_drop(&self) {
        let mut state = self.0.lock().unwrap();
        if let Some(claim) = state.claim.take() {
            state.holder = Some(claim());
        }
        state.phase = Phase::Dropping;
    }

    pub(super) fn finish_drop(&self, copied: bool) {
        let mut state = self.0.lock().unwrap();
        // A target such as Chromium can return COPY from Drop before the
        // app's UI starts extraction. Its retained data object stays usable.
        state.phase = if copied && state.phase == Phase::Dropping {
            Phase::Accepted
        } else {
            state.holder.take();
            Phase::Closed
        };
    }

    fn request_contents(&self) -> Result<()> {
        if matches!(
            self.0.lock().unwrap().phase,
            Phase::Dropping | Phase::Accepted
        ) {
            Ok(())
        } else {
            Err(STG_E_ACCESSDENIED.into())
        }
    }
}

struct Formats {
    descriptor: u16,
    description: u16,
    in_drag_loop: u16,
    preferred: u16,
    contents: u16,
    target_reports: [u16; 3],
}

impl Formats {
    fn register() -> Result<Self> {
        fn register(name: PCWSTR) -> Result<u16> {
            let id = unsafe { RegisterClipboardFormatW(name) };
            if id == 0 {
                return Err(windows::core::Error::from_thread());
            }
            Ok(id as u16)
        }
        Ok(Self {
            descriptor: register(CFSTR_FILEDESCRIPTORW)?,
            description: register(CFSTR_DROPDESCRIPTION)?,
            in_drag_loop: register(CFSTR_INDRAGLOOP)?,
            preferred: register(CFSTR_PREFERREDDROPEFFECT)?,
            contents: register(CFSTR_FILECONTENTS)?,
            target_reports: [
                register(CFSTR_PERFORMEDDROPEFFECT)?,
                register(CFSTR_LOGICALPERFORMEDDROPEFFECT)?,
                register(CFSTR_PASTESUCCEEDED)?,
            ],
        })
    }
}

pub(super) fn create(
    selection: &DragSelection,
    extraction: Arc<Extraction>,
    save: Arc<Mutex<Option<SaveDrop>>>,
    lifetime: Arc<ApartmentLifetime>,
) -> Result<IDataObject> {
    let attachment = match selection.items.as_slice() {
        [file] if file.tree_entries.is_none() => Some(Attachment {
            name: file.name.clone(),
            save,
            staged: OnceLock::new(),
        }),
        _ => None,
    };
    let insert = match selection.items.as_slice() {
        [file] => file.name.clone(),
        items => format!("{} 个项目", items.len()),
    };
    Ok(DragData {
        formats: Formats::register()?,
        descriptors: selection.items.iter().map(descriptor).collect(),
        description: Mutex::new(DROPDESCRIPTION {
            r#type: DROPIMAGE_COPY,
            szMessage: shell_text("复制 %1"),
            szInsert: shell_text(&insert),
        }),
        attachment,
        extraction,
        async_mode: Mutex::new(true),
        lifetime,
    }
    .into())
}

fn descriptor(file: &DragFile) -> FILEDESCRIPTORW {
    // Only top-level items are advertised. Files owns the complete selection,
    // including every nested file and empty directory.
    let directory = file.tree_entries.is_some();
    let mut value = FILEDESCRIPTORW {
        dwFlags: (FD_ATTRIBUTES.0 | FD_UNICODE.0) as u32,
        dwFileAttributes: if directory { 0x10 } else { 0x80 },
        cFileName: shell_text(&file.name),
        ..Default::default()
    };
    if !directory {
        value.dwFlags |= FD_FILESIZE.0 as u32;
        value.nFileSizeHigh = (file.size >> 32) as u32;
        value.nFileSizeLow = file.size as u32;
    }
    value
}

fn shell_text(text: &str) -> [u16; 260] {
    let mut value = [0; 260];
    for (dst, src) in value[..259].iter_mut().zip(text.encode_utf16()) {
        *dst = src;
    }
    value
}

struct Attachment {
    name: String,
    save: Arc<Mutex<Option<SaveDrop>>>,
    staged: OnceLock<std::result::Result<Arc<StagedFile>, String>>,
}

#[implement(IDataObject, IDataObjectAsyncCapability)]
struct DragData {
    formats: Formats,
    descriptors: Vec<FILEDESCRIPTORW>,
    description: Mutex<DROPDESCRIPTION>,
    attachment: Option<Attachment>,
    extraction: Arc<Extraction>,
    async_mode: Mutex<bool>,
    lifetime: Arc<ApartmentLifetime>,
}

impl DragData {
    fn format(&self, id: u16) -> Result<FORMATETC> {
        let (tymed, index) = if id == self.formats.contents && self.attachment.is_some() {
            (TYMED_ISTREAM, 0)
        } else if [
            self.formats.descriptor,
            self.formats.description,
            self.formats.in_drag_loop,
            self.formats.preferred,
        ]
        .contains(&id)
        {
            (TYMED_HGLOBAL, -1)
        } else {
            return Err(DV_E_FORMATETC.into());
        };
        Ok(FORMATETC {
            cfFormat: id,
            dwAspect: DVASPECT_CONTENT.0,
            lindex: index,
            tymed: tymed.0 as u32,
            ..Default::default()
        })
    }

    fn validate(&self, format: *const FORMATETC, query: bool) -> Result<&FORMATETC> {
        let format = unsafe { format.as_ref() }.ok_or(E_POINTER)?;
        let offered = self.format(format.cfFormat)?;
        if !format.ptd.is_null() {
            return Err(DV_E_DVTARGETDEVICE.into());
        }
        if format.dwAspect != offered.dwAspect {
            return Err(DV_E_DVASPECT.into());
        }
        if format.tymed & offered.tymed == 0 {
            return Err(DV_E_TYMED.into());
        }
        if format.lindex != offered.lindex && !(query && offered.lindex == 0 && format.lindex == -1)
        {
            return Err(DV_E_LINDEX.into());
        }
        Ok(format)
    }

    fn contents(&self, attachment: &Attachment) -> Result<STGMEDIUM> {
        self.extraction.request_contents()?;
        let staged = attachment.staged.get_or_init(|| {
            let save = attachment
                .save
                .lock()
                .unwrap()
                .take()
                .ok_or("desktop drop was already consumed")?;
            StagedFile::receive(&attachment.name, save, self.lifetime.clone()).map_err(|error| {
                eprintln!("desktop OLE attachment extraction failed: {error}");
                error.to_string()
            })
        });
        let staged = staged
            .as_ref()
            .map_err(|error| windows::core::Error::new(STG_E_READFAULT, error))?;
        let stream = staged.stream()?;
        Ok(STGMEDIUM {
            tymed: TYMED_ISTREAM.0 as u32,
            u: STGMEDIUM_0 {
                pstm: ManuallyDrop::new(Some(stream)),
            },
            ..Default::default()
        })
    }
}

impl IDataObject_Impl for DragData_Impl {
    fn GetData(&self, format: *const FORMATETC) -> Result<STGMEDIUM> {
        let format = self.validate(format, false)?;
        let id = format.cfFormat;
        if id == self.formats.contents {
            self.contents(self.attachment.as_ref().ok_or(DV_E_FORMATETC)?)
        } else if id == self.formats.descriptor {
            let offset = core::mem::offset_of!(FILEGROUPDESCRIPTORW, fgd);
            global_medium(
                offset + core::mem::size_of_val(self.descriptors.as_slice()),
                |ptr| unsafe {
                    ptr.cast::<u32>()
                        .write_unaligned(self.descriptors.len() as u32);
                    core::ptr::copy_nonoverlapping(
                        self.descriptors.as_ptr().cast::<u8>(),
                        ptr.add(offset),
                        core::mem::size_of_val(self.descriptors.as_slice()),
                    );
                },
            )
        } else if id == self.formats.description {
            fixed_medium(*self.description.lock().unwrap())
        } else if id == self.formats.in_drag_loop {
            fixed_medium(u32::from(
                self.extraction.0.lock().unwrap().phase == Phase::Hover,
            ))
        } else {
            fixed_medium(DROPEFFECT_COPY.0)
        }
    }

    fn QueryGetData(&self, format: *const FORMATETC) -> HRESULT {
        match self.validate(format, true) {
            Ok(_) => S_OK,
            Err(error) => error.code(),
        }
    }

    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn GetCanonicalFormatEtc(&self, input: *const FORMATETC, output: *mut FORMATETC) -> HRESULT {
        let Some(input) = (unsafe { input.as_ref() }).copied() else {
            return E_POINTER;
        };
        if output.is_null() {
            return E_POINTER;
        }
        unsafe {
            output.write(FORMATETC {
                ptd: core::ptr::null_mut(),
                ..input
            });
        }
        DATA_S_SAMEFORMATETC
    }

    fn SetData(
        &self,
        format: *const FORMATETC,
        medium: *const STGMEDIUM,
        free: BOOL,
    ) -> Result<()> {
        let format = unsafe { format.as_ref() }.ok_or(E_POINTER)?;
        let medium = unsafe { medium.as_ref() }.ok_or(E_POINTER)?;
        if medium.tymed != TYMED_HGLOBAL.0 as u32 {
            return Err(DV_E_TYMED.into());
        }
        if format.cfFormat == self.formats.description {
            let handle = unsafe { medium.u.hGlobal };
            if unsafe { GlobalSize(handle) } < size_of::<DROPDESCRIPTION>() {
                return Err(DV_E_FORMATETC.into());
            }
            let pointer = unsafe { GlobalLock(handle) }.cast::<DROPDESCRIPTION>();
            if pointer.is_null() {
                return Err(windows::core::Error::from_thread());
            }
            *self.description.lock().unwrap() = unsafe { pointer.read_unaligned() };
            unsafe {
                let _ = GlobalUnlock(handle);
            }
        } else if !self.formats.target_reports.contains(&format.cfFormat) {
            return Err(DV_E_FORMATETC.into());
        }
        if free.as_bool() {
            unsafe {
                ReleaseStgMedium(&mut medium.clone());
            }
        }
        Ok(())
    }

    fn EnumFormatEtc(&self, direction: u32) -> Result<IEnumFORMATETC> {
        if direction != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        let mut available = vec![self.format(self.formats.descriptor)?];
        if self.attachment.is_some() {
            available.push(self.format(self.formats.contents)?);
        }
        for id in [
            self.formats.description,
            self.formats.in_drag_loop,
            self.formats.preferred,
        ] {
            available.push(self.format(id)?);
        }
        unsafe { SHCreateStdEnumFmtEtc(&available) }
    }

    fn DAdvise(&self, _: *const FORMATETC, _: u32, _: Ref<IAdviseSink>) -> Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn DUnadvise(&self, _: u32) -> Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn EnumDAdvise(&self) -> Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

impl IDataObjectAsyncCapability_Impl for DragData_Impl {
    fn SetAsyncMode(&self, enabled: BOOL) -> Result<()> {
        *self.async_mode.lock().unwrap() = enabled.as_bool();
        Ok(())
    }

    fn GetAsyncMode(&self) -> Result<BOOL> {
        Ok((self.attachment.is_some() && *self.async_mode.lock().unwrap()).into())
    }

    fn StartOperation(&self, _: Ref<IBindCtx>) -> Result<()> {
        let mut state = self.extraction.0.lock().unwrap();
        if self.attachment.is_none() || !matches!(state.phase, Phase::Dropping | Phase::Accepted) {
            return Err(STG_E_ACCESSDENIED.into());
        }
        state.asynchronous = true;
        Ok(())
    }

    fn InOperation(&self) -> Result<BOOL> {
        Ok(self.extraction.0.lock().unwrap().asynchronous.into())
    }

    fn EndOperation(&self, result: HRESULT, _: Ref<IBindCtx>, effect: u32) -> Result<()> {
        let mut state = self.extraction.0.lock().unwrap();
        if !state.asynchronous {
            return Err(STG_E_ACCESSDENIED.into());
        }
        state.asynchronous = false;
        state.holder.take();
        state.phase = Phase::Closed;
        eprintln!("desktop OLE extraction returned {result:?}, effect {effect}");
        Ok(())
    }
}

fn fixed_medium<T: Copy>(value: T) -> Result<STGMEDIUM> {
    global_medium(size_of::<T>(), |ptr| unsafe {
        ptr.cast::<T>().write_unaligned(value)
    })
}

fn global_medium(size: usize, initialize: impl FnOnce(*mut u8)) -> Result<STGMEDIUM> {
    unsafe {
        let memory = GlobalAlloc(GMEM_MOVEABLE, size)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        path::PathBuf,
        sync::atomic::{AtomicUsize, Ordering},
    };
    use windows::Win32::System::Com::{IStream, STREAM_SEEK_SET};

    const NAME: &str = "MioCube-234 资料.txt";
    const BODY: &[u8] = b"MIO234-COM-STREAM\nbytes-already-verified\n";

    fn fixture(
        fail: bool,
    ) -> (
        IDataObject,
        Arc<Extraction>,
        Arc<AtomicUsize>,
        Arc<Mutex<Option<PathBuf>>>,
    ) {
        let selection = DragSelection {
            items: vec![DragFile {
                id: "23400000000000000000000000000000".into(),
                name: NAME.into(),
                size: BODY.len() as u64,
                tree_entries: None,
            }],
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let directory = Arc::new(Mutex::new(None));
        let saved_directory = directory.clone();
        let saved_calls = calls.clone();
        let save: SaveDrop = Box::new(move |path| {
            saved_calls.fetch_add(1, Ordering::SeqCst);
            *saved_directory.lock().unwrap() = Some(path.clone());
            let (done, result) = tokio::sync::oneshot::channel();
            if fail {
                done.send(Err("fixture Files save failed".into())).unwrap();
            } else {
                std::fs::write(path.join(NAME), BODY)?;
                done.send(Ok(())).unwrap();
            }
            Ok(result)
        });
        let extraction = Arc::new(Extraction::default());
        let object = create(
            &selection,
            extraction.clone(),
            Arc::new(Mutex::new(Some(save))),
            Arc::new(ApartmentLifetime(0)),
        )
        .unwrap();
        (object, extraction, calls, directory)
    }

    fn read_exact(stream: &IStream, expected: &[u8]) {
        let mut bytes = vec![0; expected.len()];
        let mut count = u32::MAX;
        let result = unsafe {
            stream.Read(
                bytes.as_mut_ptr().cast(),
                bytes.len() as u32,
                Some(&mut count),
            )
        };
        assert_eq!(result, S_OK);
        assert_eq!(count as usize, expected.len());
        assert_eq!(bytes, expected);
    }

    fn contents_format() -> FORMATETC {
        FORMATETC {
            cfFormat: Formats::register().unwrap().contents,
            dwAspect: DVASPECT_CONTENT.0,
            lindex: 0,
            tymed: TYMED_ISTREAM.0 as u32,
            ..Default::default()
        }
    }

    #[test]
    fn com_contents_wait_for_drop_and_outlive_data_object_without_refetching() {
        let _apartment = super::super::super::Apartment::open().unwrap();
        let (object, extraction, calls, directory) = fixture(false);
        let formats = Formats::register().unwrap();
        let contents = contents_format();
        unsafe {
            let enumeration = object.EnumFormatEtc(DATADIR_GET.0 as u32).unwrap();
            let mut advertised = [FORMATETC::default(); 8];
            let mut fetched = 0;
            enumeration
                .Next(&mut advertised, Some(&mut fetched))
                .ok()
                .unwrap();
            assert!(
                advertised[..fetched as usize]
                    .iter()
                    .any(|f| f.cfFormat == formats.contents)
            );
            for format in &advertised[..fetched as usize] {
                assert_eq!(object.QueryGetData(format), S_OK);
                if format.cfFormat != formats.contents {
                    let mut medium = object.GetData(format).unwrap();
                    if format.cfFormat == formats.descriptor {
                        let memory = medium.u.hGlobal;
                        let pointer = GlobalLock(memory).cast::<FILEGROUPDESCRIPTORW>();
                        assert!(!pointer.is_null());
                        let count = (*pointer).cItems;
                        let name = (*pointer).fgd[0].cFileName;
                        assert_eq!(count, 1);
                        let end = name.iter().position(|u| *u == 0).unwrap();
                        assert_eq!(String::from_utf16(&name[..end]).unwrap(), NAME);
                        let _ = GlobalUnlock(memory);
                    }
                    ReleaseStgMedium(&mut medium);
                }
            }
            assert_eq!(
                object.GetData(&contents).err().unwrap().code(),
                STG_E_ACCESSDENIED
            );
            let invalid = FORMATETC {
                lindex: 1,
                ..contents
            };
            assert_eq!(object.GetData(&invalid).err().unwrap().code(), DV_E_LINDEX);
            assert_eq!(calls.load(Ordering::SeqCst), 0);
            assert!(directory.lock().unwrap().is_none());
            extraction.begin_drop();
            assert_eq!(object.GetData(&invalid).err().unwrap().code(), DV_E_LINDEX);
            assert_eq!(calls.load(Ordering::SeqCst), 0);
            let mut medium = object.GetData(&contents).unwrap();
            assert_eq!(medium.tymed, TYMED_ISTREAM.0 as u32);
            let first = medium.u.pstm.as_ref().unwrap().clone();
            ReleaseStgMedium(&mut medium);
            extraction.finish_drop(true);
            let mut medium = object.GetData(&contents).unwrap();
            let second = medium.u.pstm.as_ref().unwrap().clone();
            ReleaseStgMedium(&mut medium);
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            read_exact(&first, BODY);
            first.Seek(5, STREAM_SEEK_SET, None).unwrap();
            read_exact(&first, &BODY[5..]);
            read_exact(&second, BODY);
            let staged = directory.lock().unwrap().clone().unwrap();
            drop(object);
            assert!(staged.join(NAME).is_file());
            second.Seek(0, STREAM_SEEK_SET, None).unwrap();
            read_exact(&second, BODY);
            drop(first);
            assert!(staged.exists());
            drop(second);
            assert!(
                !staged.exists(),
                "last COM stream release removes its staged file"
            );
        }
    }

    #[test]
    fn com_contents_report_files_failure_without_retrying_or_leaking_staging() {
        let _apartment = super::super::super::Apartment::open().unwrap();
        let (object, extraction, calls, directory) = fixture(true);
        extraction.begin_drop();
        extraction.finish_drop(true);
        for _ in 0..2 {
            assert_eq!(
                unsafe { object.GetData(&contents_format()) }
                    .err()
                    .unwrap()
                    .code(),
                STG_E_READFAULT
            );
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(!directory.lock().unwrap().as_ref().unwrap().exists());
    }
}

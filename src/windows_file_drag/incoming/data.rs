use super::{ApartmentLifetime, Release, SaveDrop, stream::StagedSelection};
use crate::{
    native_file_transfer::DragSelection,
    windows_clipboard_com::{
        descriptor_medium, file_descriptor, fixed_medium, register, shell_text, validate_format,
    },
};
use std::{
    collections::BTreeSet,
    mem::ManuallyDrop,
    sync::{Arc, Mutex, OnceLock},
};
use tokio_util::sync::CancellationToken;
use windows::{
    Win32::{
        Foundation::{
            DATA_S_SAMEFORMATETC, DV_E_FORMATETC, DV_E_LINDEX, DV_E_TYMED, E_NOTIMPL, E_POINTER,
            OLE_E_ADVISENOTSUPPORTED, S_OK, STG_E_ACCESSDENIED, STG_E_READFAULT,
        },
        System::{
            Com::{
                DATADIR_GET, DVASPECT_CONTENT, FORMATETC, IAdviseSink, IBindCtx, IDataObject,
                IDataObject_Impl, IEnumFORMATETC, IEnumSTATDATA, STGMEDIUM, STGMEDIUM_0,
                TYMED_HGLOBAL, TYMED_ISTREAM,
            },
            Memory::{GlobalLock, GlobalSize, GlobalUnlock},
            Ole::{DROPEFFECT_COPY, ReleaseStgMedium},
        },
        UI::Shell::{
            CFSTR_DROPDESCRIPTION, CFSTR_FILECONTENTS, CFSTR_FILEDESCRIPTORW, CFSTR_INDRAGLOOP,
            CFSTR_LOGICALPERFORMEDDROPEFFECT, CFSTR_PASTESUCCEEDED, CFSTR_PERFORMEDDROPEFFECT,
            CFSTR_PREFERREDDROPEFFECT, DROPDESCRIPTION, DROPIMAGE_COPY, FILEDESCRIPTORW,
            IDataObjectAsyncCapability, IDataObjectAsyncCapability_Impl, SHCreateStdEnumFmtEtc,
        },
    },
    core::{BOOL, HRESULT, Ref, Result, implement},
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
pub(super) struct Extraction(
    Mutex<Activity>,
    CancellationToken,
    Option<Arc<Mutex<Release>>>,
);

impl Extraction {
    pub(super) fn for_release(
        claim: Box<dyn FnOnce() -> tokio_util::sync::DropGuard + Send>,
        release: Arc<Mutex<Release>>,
    ) -> Self {
        Self(
            Mutex::new(Activity {
                claim: Some(claim),
                ..Activity::default()
            }),
            CancellationToken::new(),
            Some(release),
        )
    }

    pub(super) fn cancel_staging(&self) {
        self.1.cancel();
    }

    pub(super) fn staging_finished(&self, saved: bool) {
        if let Some(release) = &self.2 {
            let discard = release.lock().unwrap().discard.take();
            if !saved && let Some(discard) = discard {
                discard();
            }
        }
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
            self.cancel_staging();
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

// FILEGROUPDESCRIPTOR uses MAX_PATH UTF-16 slots and case-insensitive
// Windows names. Never advertise a truncated or ambiguous application tree.
fn virtual_entries(selection: &DragSelection) -> Option<Vec<VirtualEntry>> {
    let mut entries = Vec::new();
    let mut names = BTreeSet::new();
    for root in &selection.items {
        let start = entries.len();
        let directory = root.tree_entries.is_some();
        let mut add = |entries: &mut Vec<VirtualEntry>, path: String, size| {
            if path.encode_utf16().count() >= 260 || !names.insert(path.to_uppercase()) {
                return None;
            }
            entries.push(VirtualEntry { path, size });
            Some(())
        };
        add(
            &mut entries,
            root.name.clone(),
            (!directory).then_some(root.size),
        )?;
        if directory {
            for entry in root.preview.as_ref()? {
                let parent = &entries.get(start + entry.parent)?.path;
                let path = format!("{parent}\\{}", entry.name);
                add(&mut entries, path, entry.size)?;
            }
        }
    }
    Some(entries)
}

struct VirtualEntry {
    path: String,
    size: Option<u64>,
}

pub(super) fn create(
    selection: &DragSelection,
    extraction: Arc<Extraction>,
    save: Arc<Mutex<Option<SaveDrop>>>,
    lifetime: Arc<ApartmentLifetime>,
    executor: tokio::runtime::Handle,
) -> Result<(IDataObject, Option<Arc<Attachment>>)> {
    let entries = virtual_entries(selection);
    let descriptors = if let Some(entries) = &entries {
        entries
            .iter()
            .map(|entry| {
                file_descriptor(
                    &entry.path,
                    entry.size.is_none(),
                    entry.size.unwrap_or_default(),
                )
            })
            .collect()
    } else {
        // Explorer can still receive the complete tree through Files.
        selection
            .items
            .iter()
            .map(|file| file_descriptor(&file.name, file.tree_entries.is_some(), file.size))
            .collect()
    };
    let attachment = entries.map(|entries| {
        Arc::new(Attachment {
            entries,
            save,
            staged: OnceLock::new(),
            lifetime: lifetime.clone(),
            extraction: extraction.clone(),
            executor,
        })
    });
    let insert = match selection.items.as_slice() {
        [file] => file.name.clone(),
        items => format!("{} 个项目", items.len()),
    };
    let data = DragData {
        formats: Formats::register()?,
        descriptors,
        description: Mutex::new(DROPDESCRIPTION {
            r#type: DROPIMAGE_COPY,
            szMessage: shell_text("复制 %1"),
            szInsert: shell_text(&insert),
        }),
        attachment: attachment.clone(),
        extraction,
        async_mode: Mutex::new(true),
        _lifetime: lifetime,
    }
    .into();
    Ok((data, attachment))
}

pub(super) struct Attachment {
    entries: Vec<VirtualEntry>,
    save: Arc<Mutex<Option<SaveDrop>>>,
    staged: OnceLock<Result<Arc<StagedSelection>>>,
    lifetime: Arc<ApartmentLifetime>,
    extraction: Arc<Extraction>,
    executor: tokio::runtime::Handle,
}

impl Attachment {
    pub(super) fn stage(&self) -> Result<&Arc<StagedSelection>> {
        self.staged
            .get_or_init(|| {
                let save = self.save.lock().unwrap().take().ok_or(STG_E_READFAULT)?;
                let reservations = crate::file_transfer::reserve_staging(
                    self.entries.iter().filter_map(|entry| entry.size),
                    |size| {
                        use crate::{file_transfer::FileError, spool_file};
                        spool_file::SPOOL_BUDGET
                            .reserve_file(size)
                            .map_err(|limit| match limit {
                                spool_file::SpoolLimit::PerFile => FileError::InvalidFile,
                                spool_file::SpoolLimit::Process => FileError::Busy,
                            })
                    },
                )
                .map_err(|error| {
                    use windows::Win32::Foundation::{E_INVALIDARG, ERROR_BUSY};
                    self.extraction.staging_finished(false);
                    if matches!(error, crate::file_transfer::FileError::Busy) {
                        HRESULT::from_win32(ERROR_BUSY.0)
                    } else {
                        E_INVALIDARG
                    }
                })?;
                StagedSelection::receive(
                    save,
                    reservations,
                    self.lifetime.clone(),
                    self.extraction.1.clone(),
                    self.extraction.clone(),
                    &self.executor,
                )
                .map_err(|_| {
                    self.extraction.staging_finished(false);
                    STG_E_READFAULT.into()
                })
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    fn file(&self, index: i32) -> Option<(&str, u64)> {
        let entry = self.entries.get(usize::try_from(index).ok()?)?;
        entry.size.map(|size| (entry.path.as_str(), size))
    }

    fn first_file(&self) -> Option<i32> {
        self.entries
            .iter()
            .position(|entry| entry.size.is_some())
            .map(|index| index as i32)
    }
}

#[implement(IDataObject, IDataObjectAsyncCapability)]
struct DragData {
    formats: Formats,
    descriptors: Vec<FILEDESCRIPTORW>,
    description: Mutex<DROPDESCRIPTION>,
    attachment: Option<Arc<Attachment>>,
    extraction: Arc<Extraction>,
    async_mode: Mutex<bool>,
    _lifetime: Arc<ApartmentLifetime>,
}

impl DragData {
    fn format(&self, id: u16) -> Result<FORMATETC> {
        let (tymed, index) = if id == self.formats.contents {
            let index = self
                .attachment
                .as_ref()
                .and_then(|attachment| attachment.first_file())
                .ok_or(DV_E_FORMATETC)?;
            (TYMED_ISTREAM, index)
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

    fn validate(&self, format: FORMATETC, query: bool) -> Result<FORMATETC> {
        let offered = self.format(format.cfFormat)?;
        validate_format(&format, offered.tymed)?;
        let valid = if format.cfFormat == self.formats.contents {
            (query && format.lindex == -1)
                || self
                    .attachment
                    .as_ref()
                    .is_some_and(|attachment| attachment.file(format.lindex).is_some())
        } else {
            format.lindex == offered.lindex
        };
        if !valid {
            return Err(DV_E_LINDEX.into());
        }
        Ok(format)
    }

    fn contents(&self, index: i32) -> Result<STGMEDIUM> {
        self.extraction.request_contents()?;
        let attachment = self.attachment.as_ref().ok_or(DV_E_FORMATETC)?;
        let (name, size) = attachment.file(index).ok_or(DV_E_LINDEX)?;
        let stream = attachment.stage()?.stream(name, size);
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
        let format = self.validate(unsafe { format.as_ref() }.copied().ok_or(E_POINTER)?, false)?;
        let id = format.cfFormat;
        if id == self.formats.contents {
            self.contents(format.lindex)
        } else if id == self.formats.descriptor {
            descriptor_medium(&self.descriptors)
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
        let Some(format) = (unsafe { format.as_ref() }).copied() else {
            return E_POINTER;
        };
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
        if let Ok(format) = self.format(self.formats.contents) {
            available.push(format);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_file_transfer::{DragEntry, DragFile};
    use std::{
        path::PathBuf,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    use windows::Win32::{
        Foundation::S_FALSE,
        System::Com::{IStream, STREAM_SEEK_CUR, STREAM_SEEK_SET},
        UI::Shell::FILEGROUPDESCRIPTORW,
    };

    const NAME: &str = "MioCube-234 资料.txt";
    const BODY: &[u8] = b"MIO234-COM-STREAM\nbytes-already-verified\n";

    fn fixture(
        fail: bool,
        body: &'static [u8],
        size: u64,
        executor: tokio::runtime::Handle,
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
                size,
                tree_entries: None,
                preview: None,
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
                std::fs::write(path.join(NAME), body)?;
                done.send(Ok(())).unwrap();
            }
            Ok(result)
        });
        let extraction = Arc::new(Extraction::default());
        let (object, _) = create(
            &selection,
            extraction.clone(),
            Arc::new(Mutex::new(Some(save))),
            Arc::new(ApartmentLifetime {
                thread_id: 0,
                stopping: Arc::new(AtomicBool::new(false)),
            }),
            executor,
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
    fn com_contents_rejects_oversize_staging_before_creating_a_directory() {
        let _apartment = super::super::super::Apartment::open().unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let (object, extraction, calls, directory) = fixture(
            false,
            b"",
            crate::spool_file::MAX_SPOOL_BYTES + 1,
            runtime.handle().clone(),
        );
        extraction.begin_drop();
        for _ in 0..2 {
            let error = unsafe { object.GetData(&contents_format()) }.err().unwrap();
            assert_eq!(error.code(), windows::Win32::Foundation::E_INVALIDARG);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(directory.lock().unwrap().is_none());
    }

    #[test]
    fn com_contents_wait_for_drop_and_outlive_data_object_without_refetching() {
        let _apartment = super::super::super::Apartment::open().unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let (object, extraction, calls, directory) =
            fixture(false, BODY, BODY.len() as u64, runtime.handle().clone());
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
            read_exact(&first, &BODY[..5]);
            read_exact(&first, &BODY[5..10]);
            let mut last = vec![0u8; BODY.len()];
            let mut count = 0;
            assert_eq!(
                first.Read(
                    last.as_mut_ptr().cast(),
                    last.len() as u32,
                    Some(&mut count),
                ),
                S_FALSE
            );
            assert_eq!(count as usize, BODY.len() - 10);
            assert_eq!(&last[..count as usize], &BODY[10..]);
            let mut position = 0;
            first.Seek(0, STREAM_SEEK_CUR, Some(&mut position)).unwrap();
            assert_eq!(position, BODY.len() as u64);
            assert_eq!(
                first.Read(last.as_mut_ptr().cast(), 1, Some(&mut count)),
                S_FALSE
            );
            assert_eq!(count, 0);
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
            drop(runtime);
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
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let (object, extraction, calls, directory) =
            fixture(true, BODY, BODY.len() as u64, runtime.handle().clone());
        extraction.begin_drop();
        extraction.finish_drop(true);
        for _ in 0..2 {
            let mut medium = unsafe { object.GetData(&contents_format()).unwrap() };
            let stream = unsafe { medium.u.pstm.as_ref().unwrap().clone() };
            unsafe { ReleaseStgMedium(&mut medium) };
            let mut byte = 0u8;
            let mut count = 1u32;
            assert_eq!(
                unsafe { stream.Read((&mut byte as *mut u8).cast(), 1, Some(&mut count)) },
                STG_E_READFAULT
            );
            assert_eq!(count, 0);
        }
        drop(object);
        drop(runtime);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(!directory.lock().unwrap().as_ref().unwrap().exists());
    }

    #[test]
    fn com_empty_contents_only_report_eof_after_successful_staging() {
        let _apartment = super::super::super::Apartment::open().unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        for (fail, expected) in [(false, S_FALSE), (true, STG_E_READFAULT)] {
            let (object, extraction, _, _) = fixture(fail, b"", 0, runtime.handle().clone());
            extraction.begin_drop();
            extraction.finish_drop(true);
            let mut medium = unsafe { object.GetData(&contents_format()).unwrap() };
            let stream = unsafe { medium.u.pstm.as_ref().unwrap().clone() };
            unsafe { ReleaseStgMedium(&mut medium) };
            let mut byte = 0u8;
            let mut count = 1u32;
            assert_eq!(
                unsafe { stream.Read((&mut byte as *mut u8).cast(), 1, Some(&mut count)) },
                expected
            );
            assert_eq!(count, 0);
        }
    }

    #[test]
    fn com_selection_previews_multiple_files_and_empty_nested_directories() {
        let _apartment = super::super::super::Apartment::open().unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let selection = DragSelection {
            items: vec![
                DragFile {
                    id: "23400000000000000000000000000000".into(),
                    name: "standalone.txt".into(),
                    size: BODY.len() as u64,
                    tree_entries: None,
                    preview: None,
                },
                DragFile {
                    id: "23400000000000000000000000000001".into(),
                    name: "tree".into(),
                    size: BODY.len() as u64,
                    tree_entries: Some(3),
                    preview: Some(vec![
                        DragEntry {
                            parent: 0,
                            name: "nested".into(),
                            size: None,
                        },
                        DragEntry {
                            parent: 1,
                            name: "empty".into(),
                            size: None,
                        },
                        DragEntry {
                            parent: 1,
                            name: "body.txt".into(),
                            size: Some(BODY.len() as u64),
                        },
                    ]),
                },
            ],
        };
        assert!(selection.valid());
        let entries = virtual_entries(&selection).unwrap();
        assert_eq!(
            entries
                .iter()
                .map(|entry| (entry.path.as_str(), entry.size.is_none()))
                .collect::<Vec<_>>(),
            [
                ("standalone.txt", false),
                ("tree", true),
                (r"tree\nested", true),
                (r"tree\nested\empty", true),
                (r"tree\nested\body.txt", false)
            ]
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let staging_calls = calls.clone();
        let save: SaveDrop = Box::new(move |path| {
            staging_calls.fetch_add(1, Ordering::SeqCst);
            std::fs::create_dir_all(path.join(r"tree\nested\empty"))?;
            std::fs::write(path.join("standalone.txt"), BODY)?;
            std::fs::write(path.join(r"tree\nested\body.txt"), BODY)?;
            let (done, result) = tokio::sync::oneshot::channel();
            done.send(Ok(())).unwrap();
            Ok(result)
        });
        let extraction = Arc::new(Extraction::default());
        let (object, _) = create(
            &selection,
            extraction.clone(),
            Arc::new(Mutex::new(Some(save))),
            Arc::new(ApartmentLifetime {
                thread_id: 0,
                stopping: Arc::new(AtomicBool::new(false)),
            }),
            runtime.handle().clone(),
        )
        .unwrap();
        let mut format = contents_format();
        for index in [0, 4] {
            format.lindex = index;
            assert_eq!(unsafe { object.QueryGetData(&format) }, S_OK);
            assert_eq!(
                unsafe { object.GetData(&format).err().unwrap().code() },
                STG_E_ACCESSDENIED
            );
        }
        format.lindex = 3;
        assert_eq!(unsafe { object.QueryGetData(&format) }, DV_E_LINDEX);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        extraction.begin_drop();
        for index in [0, 4] {
            format.lindex = index;
            let mut medium = unsafe { object.GetData(&format).unwrap() };
            let stream = unsafe { medium.u.pstm.as_ref().unwrap().clone() };
            unsafe { ReleaseStgMedium(&mut medium) };
            read_exact(&stream, BODY);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}

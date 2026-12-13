//! Shell virtual-file `IDataObject` and streaming `IStream` for Windows clipboard relay.
use crate::{
    clipboard::{
        ClipboardError, FileSelectionEntry, FileSelectionManifest, Format, OPERATION_TIMEOUT,
        warn_file_failure,
    },
    clipboard_file_reader::{ClipboardFileReader, SpoolFile},
    system_clipboard::{DelayedEntry, FileAccess, FileChunk, PasteLease, RenderRequest},
    windows_clipboard_com::{
        copy_chunk, copy_stream_to, descriptor_medium, file_descriptor, fixed_medium, register,
        stream_stat, validate_format, wait_pumping, write_if_present,
    },
};
use std::{
    ffi::c_void,
    io::{self, SeekFrom},
    mem::ManuallyDrop,
    sync::{Arc, Mutex},
    time::Instant,
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use windows::{
    Win32::{
        Foundation::{
            DATA_S_SAMEFORMATETC, DV_E_FORMATETC, DV_E_LINDEX, DV_E_TYMED, E_NOTIMPL, E_POINTER,
            OLE_E_ADVISENOTSUPPORTED, S_FALSE, S_OK, STG_E_ACCESSDENIED, STG_E_INVALIDFUNCTION,
            STG_E_READFAULT, STG_E_SEEKERROR,
        },
        System::{
            Com::{
                DATADIR_GET, DVASPECT_CONTENT, FORMATETC, IAdviseSink, IBindCtx, IDataObject,
                IDataObject_Impl, IEnumFORMATETC, IEnumSTATDATA, ISequentialStream_Impl, IStream,
                IStream_Impl, LOCKTYPE, STATFLAG, STATSTG, STGC, STGMEDIUM, STGMEDIUM_0,
                STREAM_SEEK, STREAM_SEEK_CUR, STREAM_SEEK_END, STREAM_SEEK_SET, TYMED_HGLOBAL,
                TYMED_ISTREAM,
            },
            Ole::{DROPEFFECT_COPY, ReleaseStgMedium},
        },
        UI::Shell::{
            CFSTR_FILECONTENTS, CFSTR_FILEDESCRIPTORW, CFSTR_LOGICALPERFORMEDDROPEFFECT,
            CFSTR_PASTESUCCEEDED, CFSTR_PERFORMEDDROPEFFECT, CFSTR_PREFERREDDROPEFFECT,
            IDataObjectAsyncCapability, IDataObjectAsyncCapability_Impl, SHCreateStdEnumFmtEtc,
        },
    },
    core::{BOOL, HRESULT, IUnknownImpl, Ref, Result, implement},
};

// Bounded prefetch depth: 16 * 256 KiB = 4 MiB ahead of Explorer reads.
// Combined with the 4 MiB reader window, total memory stays within 4-8 MiB.
const PREFETCH_CHUNKS: usize = 16;
const COM_READ_CHUNK: usize = 256 * 1024;

struct FileFormats {
    descriptor: u16,
    contents: u16,
    preferred: u16,
    target_reports: [u16; 3],
}

impl FileFormats {
    fn register() -> Result<Self> {
        Ok(Self {
            descriptor: register(CFSTR_FILEDESCRIPTORW)?,
            contents: register(CFSTR_FILECONTENTS)?,
            preferred: register(CFSTR_PREFERREDDROPEFFECT)?,
            target_reports: [
                register(CFSTR_PERFORMEDDROPEFFECT)?,
                register(CFSTR_LOGICALPERFORMEDDROPEFFECT)?,
                register(CFSTR_PASTESUCCEEDED)?,
            ],
        })
    }
}

pub(super) fn create(
    entry: Arc<DelayedEntry>,
    requests: mpsc::Sender<RenderRequest>,
    tokio: tokio::runtime::Handle,
    rendered: Arc<dyn Fn(std::result::Result<(), ClipboardError>) + Send + Sync>,
) -> Result<IDataObject> {
    Ok(ClipboardFileData {
        formats: FileFormats::register()?,
        entry,
        requests,
        tokio,
        rendered,
        manifest: Mutex::new(None),
        async_state: Mutex::new(AsyncState::default()),
    }
    .into())
}

#[implement(IDataObject, IDataObjectAsyncCapability)]
struct ClipboardFileData {
    formats: FileFormats,
    entry: Arc<DelayedEntry>,
    requests: mpsc::Sender<RenderRequest>,
    tokio: tokio::runtime::Handle,
    rendered: Arc<dyn Fn(std::result::Result<(), ClipboardError>) + Send + Sync>,
    manifest: Mutex<Option<Arc<FileSelectionManifest>>>,
    async_state: Mutex<AsyncState>,
}

#[derive(Default)]
struct AsyncState {
    enabled: bool,
    operation: Option<AsyncOperation>,
}

struct AsyncOperation {
    lease: PasteLease,
    committed: bool,
}

impl ClipboardFileData {
    fn format(&self, id: u16) -> Result<FORMATETC> {
        let (tymed, index) = if id == self.formats.contents {
            (TYMED_ISTREAM, -1)
        } else if id == self.formats.descriptor || id == self.formats.preferred {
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

    fn validate(&self, format: FORMATETC) -> Result<FORMATETC> {
        let offered = self.format(format.cfFormat)?;
        validate_format(&format, offered.tymed)?;
        if format.cfFormat == self.formats.contents {
            self.file_info(format.lindex)?;
        } else if format.lindex != -1 {
            return Err(DV_E_LINDEX.into());
        }
        Ok(format)
    }

    fn fetch_manifest(&self) -> Result<Arc<FileSelectionManifest>> {
        let failed = |error| log_file_error("fetch_manifest", error);
        self.entry.apply_retained(|| Ok(())).map_err(failed)?;
        // CoWait pumps COM. A reentrant probe must not wait on its own fetch.
        let mut manifest = self
            .manifest
            .try_lock()
            .map_err(|_| failed(ClipboardError::Busy))?;
        if let Some(cached) = manifest.as_ref().cloned() {
            drop(manifest);
            // The provider may already have revoked access even when our
            // local ledger still allows this entry.
            check_selection(&self.entry, &self.requests, &self.tokio).inspect_err(|error| {
                warn_file_failure!(
                    "fetch_manifest",
                    variant = "check_selection",
                    hresult = error.code().0 as u32
                );
            })?;
            return self.entry.apply_retained(|| Ok(cached)).map_err(failed);
        }
        let deadline = Instant::now() + OPERATION_TIMEOUT;
        let (reply, result) = oneshot::channel();
        self.requests
            .try_send(RenderRequest::Format {
                entry: self.entry.clone(),
                format: Format::FileSelection,
                retained: true,
                deadline,
                reply,
            })
            .map_err(|_| failed(ClipboardError::Busy))?;
        let revoke = self.entry.permit_cancel();
        let body = wait_pumping(&self.tokio, deadline, async move {
            tokio::select! {
                biased;
                _ = revoke.cancelled() => Err(ClipboardError::Denied),
                reply = result => reply.map_err(|_| ClipboardError::Stopped)?,
            }
        })?
        .map_err(failed)?;
        let decoded = Arc::new(FileSelectionManifest::from_wire(&body).map_err(failed)?);
        self.entry
            .apply_retained(|| {
                *manifest = Some(decoded.clone());
                Ok(decoded)
            })
            .map_err(failed)
    }

    fn file_info(&self, index: i32) -> Result<(u32, FileSelectionEntry)> {
        if index < -1 {
            return Err(DV_E_LINDEX.into());
        }
        let manifest = self.fetch_manifest()?;
        // OLE enumerates the format with the conventional -1 slot. Accept it
        // as a request for the first file; Shell uses explicit descriptor indices.
        let (index, item) = if index == -1 {
            manifest
                .entries
                .iter()
                .enumerate()
                .find(|(_, item)| !item.directory)
        } else {
            let index = index as usize;
            manifest
                .entries
                .get(index)
                .filter(|item| !item.directory)
                .map(|item| (index, item))
        }
        .ok_or(DV_E_LINDEX)?;
        Ok((index as u32, item.clone()))
    }

    fn build_descriptors(&self) -> Result<STGMEDIUM> {
        let manifest = self.fetch_manifest()?;
        let descriptors: Vec<_> = manifest
            .entries
            .iter()
            .map(|entry| file_descriptor(&entry.path, entry.directory, entry.size))
            .collect();
        self.entry
            .apply_retained(|| Ok(descriptor_medium(&descriptors)))
            .map_err(map_error)?
    }

    fn open_contents(&self, index: i32) -> Result<STGMEDIUM> {
        let paste = self
            .async_state
            .lock()
            .unwrap()
            .operation
            .as_ref()
            .filter(|op| op.committed)
            .map(|op| op.lease.clone());
        let (index, item) = self.file_info(index)?;
        self.entry.apply_retained(|| Ok(())).map_err(map_error)?;
        let name = item
            .path
            .rsplit('\\')
            .next()
            .unwrap_or(&item.path)
            .to_owned();
        // This is a live Shell file reader, not a prewritten COM stream.
        // Explorer must be able to Read from offset zero without a prior Seek.
        let stream: IStream = ClipboardFileStream {
            entry: self.entry.clone(),
            paste,
            requests: self.requests.clone(),
            tokio: self.tokio.clone(),
            rendered: self.rendered.clone(),
            index,
            name,
            size: item.size,
            state: Mutex::new(StreamState {
                reader: ClipboardFileReader::new(item.size),
                transfer: None,
                failure: None,
                scratch: Vec::new(),
            }),
        }
        .into();
        Ok(STGMEDIUM {
            tymed: TYMED_ISTREAM.0 as u32,
            u: STGMEDIUM_0 {
                pstm: ManuallyDrop::new(Some(stream)),
            },
            ..Default::default()
        })
    }
}

impl IDataObject_Impl for ClipboardFileData_Impl {
    fn GetData(&self, format: *const FORMATETC) -> Result<STGMEDIUM> {
        let format = unsafe { format.as_ref() }.copied().ok_or(E_POINTER)?;
        let id = format.cfFormat;
        // GetData for contents shares the metadata lookup with the constructor.
        let format = if id == self.formats.contents {
            validate_format(&format, TYMED_ISTREAM.0 as u32)?;
            format
        } else {
            self.validate(format)?
        };
        if id == self.formats.descriptor {
            self.build_descriptors()
        } else if id == self.formats.contents {
            self.open_contents(format.lindex)
        } else {
            fixed_medium(DROPEFFECT_COPY.0)
        }
    }

    fn QueryGetData(&self, format: *const FORMATETC) -> HRESULT {
        let Some(format) = (unsafe { format.as_ref() }).copied() else {
            return E_POINTER;
        };
        match self.validate(format) {
            Ok(_) => S_OK,
            Err(error) => error.code(),
        }
    }

    fn GetDataHere(&self, format: *const FORMATETC, medium: *mut STGMEDIUM) -> Result<()> {
        if format.is_null() || medium.is_null() {
            return Err(E_POINTER.into());
        }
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
        if !self.formats.target_reports.contains(&format.cfFormat) {
            return Err(DV_E_FORMATETC.into());
        }
        validate_format(format, TYMED_HGLOBAL.0 as u32)?;
        if format.lindex != -1 {
            return Err(DV_E_LINDEX.into());
        }
        if medium.tymed != TYMED_HGLOBAL.0 as u32 {
            return Err(DV_E_TYMED.into());
        }
        if unsafe { medium.u.hGlobal }.is_invalid() {
            return Err(E_POINTER.into());
        }
        // Only a successful SetData can consume the caller's ownership.
        if free.as_bool() {
            let mut transferred = medium.clone();
            unsafe { ReleaseStgMedium(&mut transferred) };
        }
        Ok(())
    }

    fn EnumFormatEtc(&self, direction: u32) -> Result<IEnumFORMATETC> {
        if direction != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        let available = [
            self.format(self.formats.descriptor)?,
            self.format(self.formats.contents)?,
            self.format(self.formats.preferred)?,
        ];
        unsafe { SHCreateStdEnumFmtEtc(&available) }
    }

    fn DAdvise(&self, format: *const FORMATETC, _: u32, sink: Ref<IAdviseSink>) -> Result<u32> {
        if format.is_null() || sink.as_ref().is_none() {
            return Err(E_POINTER.into());
        }
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn DUnadvise(&self, _: u32) -> Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn EnumDAdvise(&self) -> Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

impl IDataObjectAsyncCapability_Impl for ClipboardFileData_Impl {
    fn SetAsyncMode(&self, enabled: BOOL) -> Result<()> {
        self.async_state.lock().unwrap().enabled = enabled.as_bool();
        Ok(())
    }

    fn GetAsyncMode(&self) -> Result<BOOL> {
        Ok(self.async_state.lock().unwrap().enabled.into())
    }

    fn StartOperation(&self, _: Ref<IBindCtx>) -> Result<()> {
        let failed = |error| log_file_error("StartOperation", error);
        self.entry.apply(|| Ok(())).map_err(failed)?;
        let deadline = self
            .entry
            .deadline()
            .min(Instant::now() + OPERATION_TIMEOUT);
        let lease = PasteLease::new();
        {
            let mut state = self.async_state.lock().unwrap();
            // EndOperation has no operation identifier. Even an aborted
            // successful StartOperation owns the slot until its matching End.
            if state.operation.is_some() {
                return Err(failed(ClipboardError::Busy));
            }
            state.operation = Some(AsyncOperation {
                lease: lease.clone(),
                committed: false,
            });
        }
        // CoWait may reenter this agile object; never pump while holding its mutex.
        let begin = || -> Result<()> {
            let (reply, answer) = oneshot::channel();
            self.requests
                .try_send(RenderRequest::BeginPaste {
                    entry: self.entry.clone(),
                    lease: lease.clone(),
                    reply,
                })
                .map_err(|_| failed(ClipboardError::Busy))?;
            let pending = lease.ended.clone();
            wait_pumping(&self.tokio, deadline, async move {
                tokio::select! {
                    biased;
                    result = answer => result.map_err(|_| ClipboardError::Stopped)?,
                    _ = pending.cancelled() => Err(ClipboardError::Gone),
                }
            })?
            .map_err(failed)
        };
        {
            let started = begin();
            let mut state = self.async_state.lock().unwrap();
            let started = started.and_then(|()| {
                if lease.ended.is_cancelled() {
                    Err(failed(ClipboardError::Gone))
                } else {
                    Ok(())
                }
            });
            if let Err(error) = started {
                state.operation.take();
                lease.aborted.cancel();
                return Err(error);
            }
            state.operation.as_mut().unwrap().committed = true;
        }
        // An owned, Send ComObject keeps the agile instance alive through a
        // clipboard replacement. The bounded peer lease cancels the pin even
        // if Explorer never calls EndOperation.
        let keepalive = self.to_object();
        self.tokio.spawn(async move {
            lease.ended.cancelled().await;
            drop(keepalive);
        });
        Ok(())
    }

    fn InOperation(&self) -> Result<BOOL> {
        let state = self.async_state.lock().unwrap();
        Ok(state
            .operation
            .as_ref()
            .is_some_and(|op| op.committed && !op.lease.ended.is_cancelled())
            .into())
    }

    fn EndOperation(&self, result: HRESULT, _: Ref<IBindCtx>, _effect: u32) -> Result<()> {
        let mut state = self.async_state.lock().unwrap();
        if state.operation.as_ref().is_some_and(|op| op.committed)
            && let Some(operation) = state.operation.take()
        {
            if result == S_OK {
                // The effect describes an optimized move, not copy success.
                // A verified body read may still owe the provider its receipt.
                operation.lease.ended.cancel();
            } else {
                // Wake reads before they can return more buffered bytes.
                operation.lease.aborted.cancel();
            }
        }
        Ok(())
    }
}

struct StreamState {
    reader: ClipboardFileReader,
    transfer: Option<Transfer>,
    failure: Option<HRESULT>,
    scratch: Vec<u8>,
}

impl StreamState {
    fn acknowledge(&mut self) {
        if self.reader.verified()
            && let Some(transfer) = self.transfer.as_mut()
            && let Some(ack) = transfer.verified.take()
        {
            let _ = ack.send(());
            transfer.chunks.take();
        }
    }
}

struct Transfer {
    access: Arc<FileAccess>,
    cancel: CancellationToken,
    chunks: Option<mpsc::Receiver<FileChunk>>,
    verified: Option<oneshot::Sender<()>>,
}

impl Drop for Transfer {
    fn drop(&mut self) {
        if self.verified.is_some() {
            self.cancel.cancel();
        }
    }
}

impl Transfer {
    fn next(&mut self, runtime: &tokio::runtime::Handle) -> io::Result<Option<Vec<u8>>> {
        let mut next = || -> io::Result<_> {
            self.access.check().map_err(io::Error::other)?;
            let mut chunks = self.chunks.take().ok_or(io::ErrorKind::UnexpectedEof)?;
            match chunks.try_recv() {
                Ok(FileChunk::Data(chunk)) => {
                    self.chunks = Some(chunks);
                    self.access.check().map_err(io::Error::other)?;
                    return Ok(Some(chunk));
                }
                Ok(FileChunk::Eof) => {
                    self.chunks = Some(chunks);
                    self.access.check().map_err(io::Error::other)?;
                    return Ok(None);
                }
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    self.chunks = Some(chunks);
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                Err(mpsc::error::TryRecvError::Empty) => {}
            }
            let mut access = self.access.clone();
            // Keep pumping COM while the paste is active. The shared clock
            // can move when another stream advances or renews the lease.
            let (queue, chunk) = loop {
                let deadline = access.activity.deadline();
                let (queue, result) = wait_pumping(
                    runtime,
                    deadline.into_std() + OPERATION_TIMEOUT,
                    async move {
                        let chunk = tokio::select! {
                            biased;
                            error = access.interrupted() => Some(Err(error)),
                            chunk = chunks.recv() => Some(Ok(chunk)),
                            _ = tokio::time::sleep_until(deadline) => None,
                        };
                        (chunks, chunk)
                    },
                )
                .map_err(io::Error::other)?;
                if let Some(result) = result {
                    break (queue, result);
                }
                self.access.check().map_err(io::Error::other)?;
                chunks = queue;
                access = self.access.clone();
            };
            self.chunks = Some(queue);
            self.access.check().map_err(io::Error::other)?;
            match chunk.map_err(io::Error::other)? {
                Some(FileChunk::Data(chunk)) => Ok(Some(chunk)),
                Some(FileChunk::Eof) => Ok(None),
                None => Err(io::ErrorKind::UnexpectedEof.into()),
            }
        };
        next().inspect_err(|error| {
            let kind = format!("{:?}", error.kind());
            let clipboard_error = error
                .get_ref()
                .and_then(|e| e.downcast_ref::<ClipboardError>());
            let variant = clipboard_error.map(ToString::to_string);
            warn_file_failure!(
                "Transfer::next",
                io_kind = kind.as_str(),
                clipboard_error = variant.as_deref().unwrap_or("")
            );
        })
    }
}

#[implement(IStream)]
struct ClipboardFileStream {
    entry: Arc<DelayedEntry>,
    paste: Option<PasteLease>,
    requests: mpsc::Sender<RenderRequest>,
    tokio: tokio::runtime::Handle,
    rendered: Arc<dyn Fn(std::result::Result<(), ClipboardError>) + Send + Sync>,
    index: u32,
    name: String,
    size: u64,
    state: Mutex<StreamState>,
}

impl ClipboardFileStream {
    fn start(&self) -> std::result::Result<Transfer, ClipboardError> {
        let access = Arc::new(
            self.entry
                .start_file(self.paste.as_ref())
                .inspect_err(|error| {
                    warn_file_failure!(
                        "start",
                        variant = "access",
                        clipboard_error = error.to_string().as_str(),
                        index = self.index,
                        size = self.size
                    );
                    (self.rendered)(Err(*error));
                })?,
        );
        let cancel = CancellationToken::new();
        let (chunks, queue) = mpsc::channel(PREFETCH_CHUNKS);
        let (verified, ack) = oneshot::channel();
        self.requests
            .try_send(RenderRequest::FileStream {
                access: access.clone(),
                index: self.index,
                expected_size: self.size,
                chunks,
                cancel: cancel.clone(),
                verified: ack,
            })
            .map_err(|_| {
                warn_file_failure!(
                    "start",
                    variant = "request_queue",
                    clipboard_error = "Busy",
                    index = self.index,
                    size = self.size
                );
                ClipboardError::Busy
            })?;
        Ok(Transfer {
            access,
            cancel,
            chunks: Some(queue),
            verified: Some(verified),
        })
    }

    /// The non-null COM outputs must be writable for the requested lengths.
    unsafe fn read_into(
        &self,
        state: &mut StreamState,
        buffer: *mut c_void,
        count: u32,
        read: *mut u32,
    ) -> HRESULT {
        unsafe { write_if_present(read, 0) };
        if count == 0 {
            return S_OK;
        }
        if buffer.is_null() {
            return E_POINTER;
        }
        if let Some(failure) = state.failure {
            return failure;
        }
        if state.reader.at_eof() {
            return S_FALSE;
        }
        if state.scratch.len() < COM_READ_CHUNK {
            state.scratch.resize(COM_READ_CHUNK, 0);
        }
        let mut total = 0;
        let result = (|| -> io::Result<()> {
            let StreamState {
                reader,
                transfer,
                scratch,
                ..
            } = state;
            if transfer.is_none() {
                *transfer = Some(self.start().map_err(io::Error::other)?);
            }
            while total < count {
                let limit = (count - total).min(scratch.len() as u32) as usize;
                let transfer = transfer.as_mut().expect("transfer started");
                transfer.access.check().map_err(io::Error::other)?;
                reader.retain_skipped_prefix(temporary_backing);
                let length = reader.read(
                    &mut scratch[..limit],
                    transfer,
                    || {
                        Ok((
                            self.start().map_err(io::Error::other)?,
                            temporary_backing()?,
                        ))
                    },
                    |active| active.next(&self.tokio),
                )?;
                // Fence buffered/spooled bytes at the actual COM write.
                transfer
                    .access
                    .apply(|| {
                        unsafe { copy_chunk(&scratch[..length], buffer, total as usize) };
                    })
                    .map_err(io::Error::other)?;
                total += length as u32;
                if length < limit || reader.at_eof() {
                    break;
                }
            }
            Ok(())
        })();
        unsafe { write_if_present(read, total) };
        if let Err(error) = result {
            let clipboard_error = error
                .get_ref()
                .and_then(|e| e.downcast_ref::<ClipboardError>());
            let hresult = clipboard_error
                .copied()
                .map_or(STG_E_READFAULT, map_hresult);
            let kind = format!("{:?}", error.kind());
            let variant = clipboard_error.map(ToString::to_string);
            warn_file_failure!(
                "read_into",
                io_kind = kind.as_str(),
                clipboard_error = variant.as_deref().unwrap_or(""),
                hresult = hresult.0 as u32,
                index = self.index,
                size = self.size,
                total = total
            );
            state.failure = Some(hresult);
            state.reader.discard();
            state.transfer.take();
            hresult
        } else if total == count {
            S_OK
        } else {
            S_FALSE
        }
    }
}

impl ISequentialStream_Impl for ClipboardFileStream_Impl {
    fn Read(&self, buffer: *mut c_void, count: u32, read: *mut u32) -> HRESULT {
        let Ok(mut state) = self.state.try_lock() else {
            unsafe { write_if_present(read, 0) };
            warn_file_failure!(
                "Read",
                variant = "stream_lock",
                hresult = STG_E_READFAULT.0 as u32,
                index = self.index,
                size = self.size
            );
            return STG_E_READFAULT;
        };
        let result = unsafe { self.read_into(&mut state, buffer, count, read) };
        if result.is_ok() {
            state.acknowledge();
        } else {
            warn_file_failure!(
                "Read",
                hresult = result.0 as u32,
                index = self.index,
                size = self.size
            );
        }
        result
    }

    fn Write(&self, buffer: *const c_void, count: u32, written: *mut u32) -> HRESULT {
        unsafe { write_if_present(written, 0) };
        if count != 0 && buffer.is_null() {
            E_POINTER
        } else {
            STG_E_ACCESSDENIED
        }
    }
}

impl IStream_Impl for ClipboardFileStream_Impl {
    fn Seek(&self, offset: i64, origin: STREAM_SEEK, position: *mut u64) -> Result<()> {
        let from = match origin {
            // COM treats the LARGE_INTEGER bits as unsigned for absolute seeks.
            STREAM_SEEK_SET => SeekFrom::Start(offset as u64),
            STREAM_SEEK_CUR => SeekFrom::Current(offset),
            STREAM_SEEK_END => SeekFrom::End(offset),
            _ => return Err(STG_E_INVALIDFUNCTION.into()),
        };
        let mut state = self.state.try_lock().map_err(|_| STG_E_SEEKERROR)?;
        let current = state.reader.seek(from).map_err(|_| STG_E_SEEKERROR)?;
        unsafe { write_if_present(position, current) };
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
        // Keep the receipt private to this copy even if Write reenters us.
        let Ok(mut state) = self.state.try_lock() else {
            unsafe {
                write_if_present(read, 0);
                write_if_present(written, 0);
            }
            warn_file_failure!(
                "CopyTo",
                variant = "stream_lock",
                hresult = STG_E_READFAULT.0 as u32,
                index = self.index,
                size = self.size
            );
            return Err(STG_E_READFAULT.into());
        };
        let result = unsafe {
            copy_stream_to(destination, count, read, written, |chunk| {
                let mut got = 0;
                let hr = self.read_into(
                    &mut state,
                    chunk.as_mut_ptr().cast(),
                    chunk.len() as u32,
                    &mut got,
                );
                (hr, got)
            })
        };
        if let Err(error) = &result {
            warn_file_failure!(
                "CopyTo",
                hresult = error.code().0 as u32,
                index = self.index,
                size = self.size
            );
        }
        if result.is_ok() {
            state.acknowledge();
        } else if let Some(mut transfer) = state.transfer.take() {
            // A read error already removed its transfer. Here the destination
            // rejected a write, so let the relay record it before dropping the receipt.
            state.failure = Some(STG_E_READFAULT);
            state.reader.discard();
            if transfer.verified.is_some() {
                transfer.access.fail(ClipboardError::Write);
                transfer.verified.take();
            } else {
                (self.rendered)(Err(ClipboardError::Write));
            }
        }
        result
    }

    fn Commit(&self, _: &STGC) -> Result<()> {
        Ok(())
    }

    fn Revert(&self) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn LockRegion(&self, _: u64, _: u64, _: &LOCKTYPE) -> Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }

    fn UnlockRegion(&self, _: u64, _: u64, _: u32) -> Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }

    fn Stat(&self, stats: *mut STATSTG, flags: &STATFLAG) -> Result<()> {
        if stats.is_null() {
            return Err(E_POINTER.into());
        }
        // Serve cached descriptor metadata without blocking Explorer on a network RPC.
        self.entry
            .apply_retained(|| Ok(unsafe { stream_stat(stats, *flags, self.size, &self.name) }))
            .map_err(map_error)?
    }

    fn Clone(&self) -> Result<IStream> {
        Err(E_NOTIMPL.into())
    }
}

fn check_selection(
    entry: &Arc<DelayedEntry>,
    requests: &mpsc::Sender<RenderRequest>,
    tokio: &tokio::runtime::Handle,
) -> Result<()> {
    entry.apply_retained(|| Ok(())).map_err(map_error)?;
    let (reply, answer) = oneshot::channel();
    requests
        .try_send(RenderRequest::CheckSelection {
            entry: entry.clone(),
            reply,
        })
        .map_err(|_| map_error(ClipboardError::Busy))?;
    let revoke = entry.permit_cancel();
    wait_pumping(tokio, Instant::now() + OPERATION_TIMEOUT, async move {
        tokio::select! {
            biased;
            _ = revoke.cancelled() => Err(ClipboardError::Denied),
            result = answer => result.map_err(|_| ClipboardError::Stopped)?,
        }
    })?
    .map_err(map_error)
}

fn map_hresult(error: ClipboardError) -> HRESULT {
    match error {
        ClipboardError::Denied
        | ClipboardError::FilesDenied
        | ClipboardError::FilesDisabled
        | ClipboardError::Disabled => STG_E_ACCESSDENIED,
        ClipboardError::Transport => {
            HRESULT::from_win32(windows::Win32::Foundation::ERROR_NETWORK_UNREACHABLE.0)
        }
        _ => STG_E_READFAULT,
    }
}

fn map_error(error: ClipboardError) -> windows::core::Error {
    windows::core::Error::new(map_hresult(error), error.diagnostic_summary())
}

fn log_file_error(operation: &'static str, error: ClipboardError) -> windows::core::Error {
    let mapped = map_error(error);
    warn_file_failure!(
        operation,
        clipboard_error = error.to_string().as_str(),
        hresult = mapped.code().0 as u32
    );
    mapped
}

fn temporary_backing() -> io::Result<SpoolFile> {
    crate::spool_file::SpoolFile::create_delete_on_close_temp()
}

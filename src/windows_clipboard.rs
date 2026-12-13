//! Win32 clipboard owner on the interactive desktop.
use super::*;
use crate::clipboard::{
    HtmlFragment, MAX_HTML_BYTES, MAX_PNG_BYTES, MAX_TEXT_BYTES, OPERATION_TIMEOUT,
};
use ::windows::{
    Win32::{
        Foundation::{S_FALSE, S_OK},
        System::{
            Com::IDataObject,
            Ole::{OleInitialize, OleSetClipboard, OleUninitialize},
            RemoteDesktop::ProcessIdToSessionId,
        },
        UI::Shell::{DragQueryFileW, HDROP, IDataObjectAsyncCapability},
    },
    core::Interface,
};
use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    ffi::{OsString, c_void},
    os::windows::ffi::OsStringExt,
    path::PathBuf,
    ptr::null_mut,
    sync::mpsc::{Receiver, SyncSender, sync_channel},
    thread,
    time::Duration,
};

type Handle = *mut c_void;

#[path = "windows_clipboard_files.rs"]
mod files;
#[path = "windows_clipboard_html.rs"]
mod html;
#[path = "windows_clipboard_image.rs"]
mod image;

#[repr(C)]
struct UserFlags {
    inherit: i32,
    reserved: i32,
    flags: u32,
}

#[repr(C)]
struct WindowClass {
    style: u32,
    procedure: unsafe extern "system" fn(Handle, u32, usize, isize) -> isize,
    class_extra: i32,
    window_extra: i32,
    instance: Handle,
    icon: Handle,
    cursor: Handle,
    background: Handle,
    menu: *const u16,
    name: *const u16,
}

#[repr(C)]
struct Message {
    window: Handle,
    id: u32,
    wparam: usize,
    lparam: isize,
    time: u32,
    point: [i32; 2],
}

#[link(name = "ole32")]
unsafe extern "system" {
    #[link_name = "OleIsCurrentClipboard"]
    fn ole_is_current_clipboard_raw(data: *mut c_void) -> i32;
}

fn ole_is_current_clipboard(data: &IDataObject) -> Option<bool> {
    match unsafe { ole_is_current_clipboard_raw(data.as_raw()) } {
        hr if hr == S_OK.0 => Some(true),
        hr if hr == S_FALSE.0 => Some(false),
        _ => None,
    }
}

#[link(name = "user32")]
unsafe extern "system" {
    fn GetProcessWindowStation() -> Handle;
    fn GetUserObjectInformationW(
        object: Handle,
        index: i32,
        data: *mut c_void,
        length: u32,
        needed: *mut u32,
    ) -> i32;
    fn GetThreadDesktop(thread: u32) -> Handle;
    fn OpenInputDesktop(flags: u32, inherit: i32, access: u32) -> Handle;
    fn CloseDesktop(desktop: Handle) -> i32;
    fn RegisterClassW(class: *const WindowClass) -> u16;
    fn CreateWindowExW(
        ex: u32,
        class: *const u16,
        title: *const u16,
        style: u32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        parent: Handle,
        menu: Handle,
        instance: Handle,
        param: Handle,
    ) -> Handle;
    fn DefWindowProcW(window: Handle, message: u32, wparam: usize, lparam: isize) -> isize;
    fn GetMessageW(message: *mut Message, window: Handle, min: u32, max: u32) -> i32;
    fn DispatchMessageW(message: *const Message) -> isize;
    fn PostMessageW(window: Handle, message: u32, wparam: usize, lparam: isize) -> i32;
    fn PostQuitMessage(code: i32);
    fn DestroyWindow(window: Handle) -> i32;
    fn SetTimer(window: Handle, id: usize, interval: u32, callback: Handle) -> usize;
    fn AddClipboardFormatListener(window: Handle) -> i32;
    fn RemoveClipboardFormatListener(window: Handle) -> i32;
    fn GetClipboardOwner() -> Handle;
    fn GetOpenClipboardWindow() -> Handle;
    fn GetClipboardSequenceNumber() -> u32;
    fn OpenClipboard(window: Handle) -> i32;
    fn CloseClipboard() -> i32;
    fn EmptyClipboard() -> i32;
    fn IsClipboardFormatAvailable(format: u32) -> i32;
    fn RegisterClipboardFormatW(name: *const u16) -> u32;
    fn GetClipboardData(format: u32) -> Handle;
    fn SetClipboardData(format: u32, data: Handle) -> Handle;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleW(name: *const u16) -> Handle;
    fn GetLastError() -> u32;
    fn GetCurrentThreadId() -> u32;
    fn GlobalAlloc(flags: u32, bytes: usize) -> Handle;
    fn GlobalFree(memory: Handle) -> Handle;
    fn GlobalLock(memory: Handle) -> Handle;
    fn GlobalUnlock(memory: Handle) -> i32;
    fn GlobalSize(memory: Handle) -> usize;
}

const WM_POWERBROADCAST: u32 = 0x218;
const UNICODE_TEXT: u32 = 13;
const CF_HDROP: u32 = 15;
const DIB: u32 = 8;
const DIB_V5: u32 = 17;
const WM_DESTROY: u32 = 0x0002;
const WM_CLOSE: u32 = 0x0010;
const WM_TIMER: u32 = 0x0113;
const WM_RENDERFORMAT: u32 = 0x0305;
const WM_RENDERALLFORMATS: u32 = 0x0306;
const WM_DESTROYCLIPBOARD: u32 = 0x0307;
const WM_CLIPBOARDUPDATE: u32 = 0x031d;
const WM_RELAY_COMMAND: u32 = 0x8000;
const WM_RELAY_CLEAR: u32 = 0x8001;

struct ClipboardGuard;
impl ClipboardGuard {
    fn try_open(window: Handle) -> Option<Self> {
        (unsafe { OpenClipboard(window) } != 0).then(|| Self)
    }

    fn open(window: Handle) -> Result<Self, ClipboardError> {
        interactive()?;
        for _ in 0..10 {
            if let Some(guard) = Self::try_open(window) {
                return Ok(guard);
            }
            thread::sleep(Duration::from_millis(20));
        }
        Err(ClipboardError::Unavailable)
    }
}

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        unsafe { CloseClipboard() };
    }
}

fn sequence() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

#[derive(Clone)]
struct Observation {
    snapshot: Snapshot,
    sequence: u32,
}

enum Command {
    Read(SourceRead, oneshot::Sender<Result<Vec<u8>, ClipboardError>>),
    ReadFileRoots(
        HostRevision,
        oneshot::Sender<Result<Vec<PathBuf>, ClipboardError>>,
    ),
    Install(
        Arc<DelayedEntry>,
        HostRevision,
        Vec<Format>,
        oneshot::Sender<Result<(), ClipboardError>>,
    ),
}

#[derive(Clone, Copy)]
struct ExclusionFormats {
    monitor: u32,
    miocube_secret: u32,
}

impl ExclusionFormats {
    fn register() -> Self {
        Self {
            monitor: unsafe {
                RegisterClipboardFormatW(
                    ::windows::core::w!("ExcludeClipboardContentFromMonitorProcessing").as_ptr(),
                )
            },
            miocube_secret: unsafe {
                RegisterClipboardFormatW(::windows::core::w!("MioCubeLocalOnlySecret").as_ptr())
            },
        }
    }

    fn require_shareable(self, has_format: impl Fn(u32) -> bool) -> Result<(), ClipboardError> {
        if [self.monitor, self.miocube_secret]
            .into_iter()
            .any(|id| id == 0 || has_format(id))
        {
            Err(ClipboardError::Gone)
        } else {
            Ok(())
        }
    }
}

#[derive(Clone, Copy)]
struct FormatIds {
    html: u32,
    rtf: u32,
    png: u32,
    exclusion: ExclusionFormats,
}

impl FormatIds {
    fn register() -> Self {
        Self {
            html: unsafe { RegisterClipboardFormatW(::windows::core::w!("HTML Format").as_ptr()) },
            rtf: unsafe {
                RegisterClipboardFormatW(::windows::core::w!("Rich Text Format").as_ptr())
            },
            png: unsafe { RegisterClipboardFormatW(::windows::core::w!("PNG").as_ptr()) },
            exclusion: ExclusionFormats::register(),
        }
    }

    fn available(self) -> Vec<Format> {
        let mut formats = vec![Format::PlainUtf8];
        if self.html != 0 {
            formats.push(Format::HtmlFragment);
        }
        formats.push(Format::ImagePng);
        formats.push(Format::FileSelection);
        formats
    }

    fn observed(self) -> Vec<Format> {
        self.observed_with(available)
    }

    fn observed_with(self, has_format: impl Fn(u32) -> bool) -> Vec<Format> {
        if self.exclusion.require_shareable(&has_format).is_err() {
            return Vec::new();
        }
        if has_format(CF_HDROP) {
            // Explorer file selections are announced as virtual files only; do not
            // also publish raw local paths if a file manager populated CF_UNICODETEXT.
            return vec![Format::FileSelection];
        }
        let mut formats = Vec::new();
        if has_format(self.html) {
            formats.push(Format::HtmlFragment);
        }
        if has_format(self.png) || has_format(DIB_V5) || has_format(DIB) {
            formats.push(Format::ImagePng);
        }
        if has_format(UNICODE_TEXT) {
            formats.push(Format::PlainUtf8);
        }
        formats
    }

    fn render_slots(self, formats: &[Format]) -> Vec<(u32, Format)> {
        [
            (self.html, Format::HtmlFragment),
            (self.rtf, Format::HtmlFragment),
            (self.png, Format::ImagePng),
            // Windows can synthesize CF_DIB from this single bitmap slot.
            (DIB_V5, Format::ImagePng),
            (UNICODE_TEXT, Format::PlainUtf8),
        ]
        .into_iter()
        .filter(|(id, format)| *id != 0 && formats.contains(format))
        .collect()
    }
}

#[derive(Default)]
struct RenderCache {
    html: Option<Arc<Vec<u8>>>,
    png: Option<Arc<Vec<u8>>>,
}

struct Installed {
    entry: Arc<DelayedEntry>,
    pending: Vec<(u32, Format)>,
    cache: RenderCache,
    ole_data: Option<(IDataObject, usize)>,
}

struct Window {
    commands: Receiver<Command>,
    wake: Arc<tokio::sync::Notify>,
    requests: mpsc::Sender<RenderRequest>,
    changes: watch::Sender<Snapshot>,
    observed: Arc<Mutex<Observation>>,
    formats: FormatIds,
    installed: RefCell<Option<Installed>>,
    reader_rendered: Cell<Option<u32>>,
    closing: Cell<Option<Instant>>,
    close_reported: Cell<bool>,
    tokio: tokio::runtime::Handle,
    rendered: Arc<dyn Fn(Result<(), ClipboardError>) + Send + Sync>,
}

thread_local! {
    static WINDOW: Cell<*const Window> = const { Cell::new(std::ptr::null()) };
}

unsafe extern "system" fn window_proc(
    window: Handle,
    message: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    // The owner sets this pointer for the lifetime of its own window and pump.
    // No RefCell guard is held while making a reentrant Win32 clipboard call.
    if let Some(owner) = WINDOW.with(|slot| unsafe { slot.get().as_ref() }) {
        match message {
            WM_POWERBROADCAST if matches!(wparam, 0x12 | 0x7) => {
                owner.wake.notify_one();
                return 1;
            }
            WM_CLIPBOARDUPDATE => owner.clipboard_changed(window),
            WM_RELAY_COMMAND => owner.commands(window),
            WM_RENDERFORMAT => owner.render(window, wparam as u32),
            WM_RENDERALLFORMATS => owner.render_all(window),
            WM_DESTROYCLIPBOARD => owner.win32_owner_lost(),
            WM_RELAY_CLEAR | WM_TIMER => owner.discard_retired(window),
            WM_CLOSE => {
                if owner.closing.get().is_none() {
                    owner.closing.set(Some(Instant::now() + OPERATION_TIMEOUT));
                }
                owner.discard_retired(window);
            }
            WM_DESTROY => unsafe { PostQuitMessage(0) },
            _ => return unsafe { DefWindowProcW(window, message, wparam, lparam) },
        }
        0
    } else {
        unsafe { DefWindowProcW(window, message, wparam, lparam) }
    }
}

impl Window {
    fn ole_object(&self) -> Option<(IDataObject, usize)> {
        self.installed
            .borrow()
            .as_ref()
            .and_then(|item| item.ole_data.clone())
    }

    fn relay_owns(&self, window: Handle) -> bool {
        let current_owner = unsafe { GetClipboardOwner() } as usize;
        current_owner == window as usize
            || self.ole_object().is_some_and(|(data, owner)| {
                ole_is_current_clipboard(&data).unwrap_or(current_owner == owner)
            })
    }

    fn observe(&self, window: Handle, sequence: u32) -> Snapshot {
        let owned = self.relay_owns(window);
        let formats = self.formats.observed();
        let mut observed = self.observed.lock().unwrap();
        let snapshot = Snapshot {
            revision: HostRevision(observed.snapshot.revision.0.wrapping_add(1)),
            formats,
            owned,
        };
        *observed = Observation {
            snapshot: snapshot.clone(),
            sequence,
        };
        snapshot
    }

    fn clipboard_changed(&self, window: Handle) {
        let current = sequence();
        if self.relay_owns(window) {
            let mut observed = self.observed.lock().unwrap();
            observed.sequence = current;
            return;
        }
        if self.reader_rendered.take() == Some(current) {
            return;
        }
        if self
            .ole_object()
            .is_none_or(|(data, _)| ole_is_current_clipboard(&data) == Some(false))
        {
            self.detach_installed();
        }
        let snapshot = self.observe(window, current);
        self.changes.send_replace(snapshot);
    }

    fn check_revision(&self, revision: HostRevision) -> Result<Snapshot, ClipboardError> {
        let observed = self.observed.lock().unwrap();
        if observed.snapshot.revision != revision || observed.sequence != sequence() {
            return Err(ClipboardError::SnapshotChanged);
        }
        Ok(observed.snapshot.clone())
    }

    fn read_if_current(
        &self,
        window: Handle,
        request: SourceRead,
    ) -> Result<Vec<u8>, ClipboardError> {
        let _guard = ClipboardGuard::open(window)?;
        self.formats.exclusion.require_shareable(available)?;
        let expected = self.check_revision(request.revision)?;
        if expected.owned || !expected.formats.contains(&request.format) {
            return Err(ClipboardError::Gone);
        }
        let before = sequence();
        // A delayed source app may block inside GetClipboardData. Start the
        // read under current authority, then release the permit before Win32.
        request.authorize()?;
        let result = match request.format {
            Format::PlainUtf8 => read_unicode().map(String::into_bytes),
            Format::HtmlFragment => read_global(
                self.formats.html,
                MAX_HTML_BYTES + html::MAX_HEADER_BYTES,
                |bytes| html::parse(bytes).map(|fragment| fragment.to_wire()),
            ),
            Format::ImagePng => read_image(self.formats.png),
            Format::FileSelection => Err(ClipboardError::Unsupported),
        };
        let after = sequence();
        // GetClipboardData may ask the original application to materialize an
        // advertised format. The reader owns this transaction across both checks.
        if after != before {
            self.observed.lock().unwrap().sequence = after;
            self.reader_rendered.set(Some(after));
        }
        self.formats.exclusion.require_shareable(available)?;
        result
    }

    fn read_file_roots(
        &self,
        window: Handle,
        revision: HostRevision,
    ) -> Result<Vec<PathBuf>, ClipboardError> {
        let _guard = ClipboardGuard::open(window)?;
        self.formats.exclusion.require_shareable(available)?;
        let expected = self.check_revision(revision)?;
        if expected.owned || !expected.formats.contains(&Format::FileSelection) {
            return Err(ClipboardError::Gone);
        }
        let before = sequence();
        let result = read_hdrop();
        let after = sequence();
        if after != before {
            self.observed.lock().unwrap().sequence = after;
            self.reader_rendered.set(Some(after));
        }
        self.formats.exclusion.require_shareable(available)?;
        result
    }

    fn install(
        &self,
        window: Handle,
        delayed: Arc<DelayedEntry>,
        expected: HostRevision,
        formats: Vec<Format>,
    ) -> Result<(), ClipboardError> {
        let ole_guard;
        let installed_sequence = if formats.contains(&Format::FileSelection) {
            interactive()?;
            let data_object = files::create(
                delayed.clone(),
                self.requests.clone(),
                self.tokio.clone(),
                self.rendered.clone(),
            )
            .map_err(|_| ClipboardError::Write)?;
            let capability = data_object
                .cast::<IDataObjectAsyncCapability>()
                .map_err(|_| ClipboardError::Write)?;
            unsafe { capability.SetAsyncMode(true) }.map_err(|_| ClipboardError::Write)?;
            // OLE opens the clipboard itself; Win32 has no conditional OLE
            // setter. Do all preparation first and check the revision while
            // the clipboard is locked, immediately before handing it to OLE.
            let guard = ClipboardGuard::open(window)?;
            delayed.apply(|| Ok(()))?;
            self.check_revision(expected)?;
            let previous_sequence = sequence();
            let previous_owner = unsafe { GetClipboardOwner() };
            drop(guard);
            if unsafe { GetClipboardOwner() } != previous_owner || sequence() != previous_sequence {
                return Err(ClipboardError::SnapshotChanged);
            }
            // This is not a compare-and-set: OLE acquires the clipboard
            // after our last check. Abort on any change we can observe, but
            // a writer that wins that remaining gap cannot be recovered.
            // OLE can reenter WM_DESTROYCLIPBOARD; hold no state lock here.
            let installed = unsafe { OleSetClipboard(&data_object) }.is_ok();
            let installed_sequence = sequence();
            let ole_owner = unsafe { GetClipboardOwner() } as usize;
            match ole_is_current_clipboard(&data_object) {
                Some(false) => {
                    delayed.retire();
                    return Err(if installed || sequence() != previous_sequence {
                        ClipboardError::SnapshotChanged
                    } else {
                        ClipboardError::Write
                    });
                }
                None => {
                    delayed.retire();
                    return Err(ClipboardError::Write);
                }
                Some(true) => {}
            }
            if unsafe { GetClipboardOwner() } as usize != ole_owner {
                delayed.retire();
                return Err(ClipboardError::SnapshotChanged);
            }
            self.detach_installed();
            self.installed.replace(Some(Installed {
                entry: delayed.clone(),
                pending: Vec::new(),
                cache: RenderCache::default(),
                ole_data: Some((data_object.clone(), ole_owner)),
            }));
            // Hold the clipboard while validating and publishing the result.
            // It is safe to clean up only if the exact OLE object still owns it.
            let guard = ClipboardGuard::try_open(ole_owner as Handle);
            if !installed
                || guard.is_none()
                || unsafe { GetClipboardOwner() } as usize != ole_owner
                || sequence() != installed_sequence
                || ole_is_current_clipboard(&data_object) != Some(true)
            {
                drop(guard);
                delayed.retire();
                self.discard_retired(window);
                return Err(if installed {
                    ClipboardError::SnapshotChanged
                } else {
                    ClipboardError::Write
                });
            }
            ole_guard = guard;
            installed_sequence
        } else {
            ole_guard = None;
            let _guard = ClipboardGuard::open(window)?;
            self.check_revision(expected)?;
            let pending = self.formats.render_slots(&formats);
            delayed.apply(|| {
                if unsafe { EmptyClipboard() } == 0 {
                    return Err(ClipboardError::Write);
                }
                for (format, _) in &pending {
                    unsafe { SetClipboardData(*format, null_mut()) };
                }
                if unsafe { GetClipboardOwner() } != window
                    || pending.iter().any(|(format, _)| !available(*format))
                {
                    if unsafe { GetClipboardOwner() } == window {
                        unsafe { EmptyClipboard() };
                    }
                    return Err(ClipboardError::Write);
                }
                Ok(())
            })?;
            self.detach_installed();
            self.installed.replace(Some(Installed {
                entry: delayed.clone(),
                pending,
                cache: RenderCache::default(),
                ole_data: None,
            }));
            sequence()
        };
        if let Err(error) = delayed.apply(|| Ok(())) {
            drop(ole_guard);
            self.discard_retired(window);
            return Err(error);
        }
        if !self.relay_owns(window) {
            self.detach_installed();
            return Err(ClipboardError::SnapshotChanged);
        }
        let mut observed = self.observed.lock().unwrap();
        observed.snapshot.owned = true;
        observed.snapshot.formats = formats;
        observed.sequence = installed_sequence;
        Ok(())
    }

    fn commands(&self, window: Handle) {
        while let Ok(command) = self.commands.try_recv() {
            match command {
                Command::Read(request, reply) if !reply.is_closed() => {
                    let _ = reply.send(self.read_if_current(window, request));
                }
                Command::ReadFileRoots(revision, reply) if !reply.is_closed() => {
                    let _ = reply.send(self.read_file_roots(window, revision));
                }
                Command::Install(entry, expected, formats, reply) if !reply.is_closed() => {
                    let _ = reply.send(self.install(window, entry, expected, formats));
                }
                _ => {}
            }
        }
    }

    fn render(&self, window: Handle, id: u32) {
        let Some((entry, format, cache)) = self.installed.borrow().as_ref().and_then(|installed| {
            let format = installed.pending.iter().find(|(slot, _)| *slot == id)?.1;
            // A fetch can pump another render. Only borrow this format's
            // bytes, so an unrelated render cannot retain or restore a PNG.
            let cache = match format {
                Format::ImagePng => installed.cache.png.clone(),
                Format::HtmlFragment => installed.cache.html.clone(),
                _ => None,
            };
            Some((installed.entry.clone(), format, cache))
        }) else {
            return;
        };
        let result = self.render_entry(window, &entry, id, format, cache);
        match &result {
            Ok(cache) => {
                if let Some(installed) = self.installed.borrow_mut().as_mut()
                    && Arc::ptr_eq(&installed.entry, &entry)
                {
                    installed.pending.retain(|(slot, _)| *slot != id);
                    let pending = installed
                        .pending
                        .iter()
                        .any(|(_, remaining)| *remaining == format);
                    let retained = if pending { cache.clone() } else { None };
                    match format {
                        Format::ImagePng => installed.cache.png = retained,
                        Format::HtmlFragment => installed.cache.html = retained,
                        _ => {}
                    }
                }
            }
            Err(
                ClipboardError::Gone
                | ClipboardError::Denied
                | ClipboardError::Disabled
                | ClipboardError::SnapshotChanged,
            ) => entry.retire(),
            Err(_) => {}
        }
        (self.rendered)(result.map(drop));
    }

    fn render_entry(
        &self,
        window: Handle,
        entry: &Arc<DelayedEntry>,
        id: u32,
        format: Format,
        mut cache: Option<Arc<Vec<u8>>>,
    ) -> Result<Option<Arc<Vec<u8>>>, ClipboardError> {
        entry.apply(|| Ok(()))?;
        let bytes = match format {
            Format::PlainUtf8 => {
                let body = self.fetch(entry, format)?;
                let text = std::str::from_utf8(&body).map_err(|_| ClipboardError::Protocol)?;
                let mut bytes = Vec::with_capacity(body.len() * 2 + 2);
                for unit in text.encode_utf16().chain(std::iter::once(0)) {
                    bytes.extend_from_slice(&unit.to_le_bytes());
                }
                Cow::Owned(bytes)
            }
            Format::HtmlFragment => {
                if cache.is_none() {
                    cache = Some(Arc::new(self.fetch(entry, format)?));
                }
                let body = cache.as_ref().unwrap();
                let fragment = HtmlFragment::from_wire(body)?;
                Cow::Owned(if id == self.formats.rtf {
                    html::encode_rtf(&fragment)?
                } else {
                    html::encode(&fragment)
                })
            }
            Format::ImagePng => {
                if cache.is_none() {
                    let png = self.fetch(entry, format)?;
                    format.validate_body(&png)?;
                    cache = Some(Arc::new(png));
                }
                let png = cache.as_ref().unwrap();
                if matches!(id, DIB | DIB_V5) {
                    Cow::Owned(image::png_to_dib(png)?)
                } else {
                    Cow::Borrowed(png.as_slice())
                }
            }
            Format::FileSelection => return Err(ClipboardError::Unsupported),
        };
        // The requester already holds the clipboard during WM_RENDERFORMAT.
        entry.apply(|| {
            if unsafe { GetClipboardOwner() } != window {
                return Err(ClipboardError::Gone);
            }
            write_global(id, &bytes)
        })?;
        drop(bytes);
        Ok(cache)
    }

    fn fetch(&self, entry: &Arc<DelayedEntry>, format: Format) -> Result<Vec<u8>, ClipboardError> {
        let deadline = entry.deadline().min(Instant::now() + OPERATION_TIMEOUT);
        let (reply, result) = oneshot::channel();
        self.requests
            .try_send(RenderRequest::Format {
                entry: entry.clone(),
                format,
                retained: false,
                deadline,
                reply,
            })
            .map_err(|_| ClipboardError::Busy)?;
        let cancel = entry.cancel.clone();
        crate::windows_clipboard_com::wait_pumping(&self.tokio, deadline, async move {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(ClipboardError::Gone),
                answer = result => answer.map_err(|_| ClipboardError::Stopped)?,
            }
        })
        .map_err(|_| ClipboardError::Transport)?
    }

    fn win32_owner_lost(&self) {
        if self
            .installed
            .borrow()
            .as_ref()
            .is_some_and(|item| item.ole_data.is_none())
        {
            self.detach_installed();
        }
    }

    fn detach_installed(&self) {
        if let Some(installed) = self.installed.take() {
            installed.entry.detach();
        }
    }

    fn retire_installed(&self) {
        if let Some(installed) = self.installed.take() {
            installed.entry.retire();
        }
    }

    // Drop tracking only after clearing the exact installed object, or after
    // confirming another process owns the clipboard. Retain failures for the timer.
    fn discard_retired(&self, window: Handle) {
        let closing = self.closing.get();
        let candidate = self
            .installed
            .borrow()
            .as_ref()
            .map(|installed| (installed.entry.clone(), installed.ole_data.clone()));
        if let Some((entry, data)) = candidate
            && (closing.is_some() || entry.apply(|| Ok(())).is_err())
        {
            let cleared = if let Some((data, ole_owner)) = data {
                clear_ole(&data, ole_owner as Handle)
            } else if let Some(_guard) = ClipboardGuard::try_open(window) {
                // Check ownership under OpenClipboard, not before it.
                unsafe { GetClipboardOwner() != window || EmptyClipboard() != 0 }
            } else {
                false
            };
            if cleared
                && self
                    .installed
                    .borrow()
                    .as_ref()
                    .is_some_and(|installed| Arc::ptr_eq(&installed.entry, &entry))
            {
                if closing.is_some() {
                    self.retire_installed();
                } else {
                    self.detach_installed();
                }
            }
        }
        if let Some(deadline) = closing {
            if self.installed.borrow().is_none() {
                unsafe { PostQuitMessage(0) };
            } else if Instant::now() >= deadline && !self.close_reported.replace(true) {
                // A third party may still have the clipboard locked. Report
                // the delay but keep the owner and its retry timer alive.
                (self.rendered)(Err(ClipboardError::Write));
            }
        }
    }

    fn render_all(&self, _window: Handle) {
        // Never render additional remote data while the OS destroys the owner.
    }
}

fn clear_ole(data: &IDataObject, ole_owner: Handle) -> bool {
    if ole_is_current_clipboard(data) == Some(false) {
        return true;
    }
    // OLE uses a hidden owner window on this STA. Open with that same
    // window so a different application cannot copy between check and clear.
    let Some(_guard) = ClipboardGuard::try_open(ole_owner) else {
        return false;
    };
    match ole_is_current_clipboard(data) {
        Some(false) => true,
        Some(true) if unsafe { GetClipboardOwner() } == ole_owner => {
            if unsafe { OleSetClipboard(None) }.is_ok() {
                return true;
            }
            // If OLE cannot reopen a clipboard which we still hold, perform
            // the guarded clear directly. WM_DESTROYCLIPBOARD retires OLE's
            // object just as it does when a different application copies.
            if unsafe { GetOpenClipboardWindow() == ole_owner && GetClipboardOwner() == ole_owner }
                && ole_is_current_clipboard(data) == Some(true)
            {
                unsafe { EmptyClipboard() };
            }
            ole_is_current_clipboard(data) == Some(false)
        }
        _ => false,
    }
}

struct OleGuard;
impl Drop for OleGuard {
    fn drop(&mut self) {
        unsafe { OleUninitialize() };
    }
}

fn pump(owner: &Window, startup: SyncSender<Result<usize, ClipboardError>>) {
    if let Err(error) = interactive() {
        let _ = startup.send(Err(error));
        return;
    }
    let _ole = match unsafe { OleInitialize(None) } {
        Ok(()) => OleGuard,
        Err(_) => {
            let _ = startup.send(Err(ClipboardError::Unavailable));
            return;
        }
    };
    let result = (|| {
        let class: Vec<_> = "MioCubeClipboardRelay\0".encode_utf16().collect();
        let instance = unsafe { GetModuleHandleW(null_mut()) };
        let definition = WindowClass {
            style: 0,
            procedure: window_proc,
            class_extra: 0,
            window_extra: 0,
            instance,
            icon: null_mut(),
            cursor: null_mut(),
            background: null_mut(),
            menu: std::ptr::null(),
            name: class.as_ptr(),
        };
        if unsafe { RegisterClassW(&definition) } == 0 && unsafe { GetLastError() } != 1410 {
            return Err(ClipboardError::Unavailable);
        }
        let window = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                class.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                null_mut(),
                null_mut(),
                instance,
                null_mut(),
            )
        };
        if window.is_null() {
            return Err(ClipboardError::Unavailable);
        }
        let ready = (|| {
            let _guard = ClipboardGuard::open(window)?;
            if unsafe { AddClipboardFormatListener(window) } == 0 {
                return Err(ClipboardError::Unavailable);
            }
            if unsafe { SetTimer(window, 1, 250, null_mut()) } == 0 {
                unsafe { RemoveClipboardFormatListener(window) };
                return Err(ClipboardError::Unavailable);
            }
            owner
                .changes
                .send_replace(owner.observe(window, sequence()));
            Ok(window)
        })();
        if ready.is_err() {
            unsafe { DestroyWindow(window) };
        }
        ready
    })();
    let Ok(window) = result else {
        let _ = startup.send(Err(ClipboardError::Unavailable));
        return;
    };
    WINDOW.with(|slot| slot.set(owner));
    if startup.send(Ok(window as usize)).is_ok() {
        let mut message = std::mem::MaybeUninit::<Message>::uninit();
        while unsafe { GetMessageW(message.as_mut_ptr(), null_mut(), 0, 0) } > 0 {
            unsafe { DispatchMessageW(message.as_ptr()) };
        }
    }
    owner.retire_installed();
    unsafe {
        RemoveClipboardFormatListener(window);
        DestroyWindow(window);
    }
    WINDOW.with(|slot| slot.set(std::ptr::null()));
}

pub(crate) struct RelayHost {
    window: usize,
    commands: SyncSender<Command>,
    observed: Arc<Mutex<Observation>>,
    formats: FormatIds,
    finished: Mutex<Option<oneshot::Receiver<()>>>,
}

impl RelayHost {
    pub(crate) fn copy_local_only_secret_text(text: &str) -> Result<(), ClipboardError> {
        copy_local_only_secret_text(text)
    }

    pub fn start(
        requests: mpsc::Sender<RenderRequest>,
        wake: Arc<tokio::sync::Notify>,
        rendered: Arc<dyn Fn(Result<(), ClipboardError>) + Send + Sync>,
    ) -> Result<(Arc<Self>, watch::Receiver<Snapshot>), ClipboardError> {
        // Refuse to start before even querying the clipboard sequence or formats.
        interactive()?;
        let snapshot = Snapshot {
            revision: HostRevision(0),
            formats: Vec::new(),
            owned: false,
        };
        let (changes, observer) = watch::channel(snapshot.clone());
        let (commands, receiver) = sync_channel(16);
        let observed = Arc::new(Mutex::new(Observation {
            snapshot,
            sequence: sequence(),
        }));
        let formats = FormatIds::register();
        let thread_observed = observed.clone();
        let tokio = tokio::runtime::Handle::current();
        let (ready, startup) = sync_channel(1);
        let (done, finished) = oneshot::channel();
        let thread = thread::Builder::new()
            .name("miocube-clipboard".into())
            .spawn(move || {
                // COM interfaces are STA-local and never enter the Send closure.
                pump(
                    &Window {
                        commands: receiver,
                        wake,
                        requests,
                        changes,
                        observed: thread_observed,
                        formats,
                        installed: RefCell::new(None),
                        reader_rendered: Cell::new(None),
                        closing: Cell::new(None),
                        close_reported: Cell::new(false),
                        tokio,
                        rendered,
                    },
                    ready,
                );
                let _ = done.send(());
            })
            .map_err(|_| ClipboardError::Unavailable)?;
        match startup.recv().unwrap_or(Err(ClipboardError::Unavailable)) {
            Ok(window) => Ok((
                Arc::new(Self {
                    window,
                    commands,
                    observed,
                    formats,
                    finished: Mutex::new(Some(finished)),
                }),
                observer,
            )),
            Err(error) => {
                let _ = thread.join();
                Err(error)
            }
        }
    }

    pub fn observed(&self) -> Snapshot {
        self.observed.lock().unwrap().snapshot.clone()
    }

    pub fn formats(&self) -> Vec<Format> {
        self.formats.available()
    }

    pub fn still_current(&self, revision: HostRevision) -> bool {
        let current = self.observed.lock().unwrap();
        !current.snapshot.owned
            && current.snapshot.revision == revision
            && current.sequence == sequence()
    }

    fn post(&self, command: Command) -> Result<(), ClipboardError> {
        self.commands
            .try_send(command)
            .map_err(|_| ClipboardError::Busy)?;
        if unsafe { PostMessageW(self.window as Handle, WM_RELAY_COMMAND, 0, 0) } == 0 {
            return Err(ClipboardError::Stopped);
        }
        Ok(())
    }

    pub async fn read_if_current(&self, request: SourceRead) -> Result<Vec<u8>, ClipboardError> {
        let (reply, result) = oneshot::channel();
        self.post(Command::Read(request, reply))?;
        result.await.map_err(|_| ClipboardError::Stopped)?
    }

    pub async fn read_file_roots(
        &self,
        revision: HostRevision,
    ) -> Result<Vec<PathBuf>, ClipboardError> {
        let (reply, result) = oneshot::channel();
        self.post(Command::ReadFileRoots(revision, reply))?;
        result.await.map_err(|_| ClipboardError::Stopped)?
    }

    pub async fn install_delayed(
        &self,
        entry: Arc<DelayedEntry>,
        expected: HostRevision,
        formats: Vec<Format>,
    ) -> Result<(), ClipboardError> {
        let (reply, result) = oneshot::channel();
        self.post(Command::Install(entry, expected, formats, reply))?;
        result.await.map_err(|_| ClipboardError::Stopped)?
    }

    pub fn clear_retired(&self) {
        unsafe { PostMessageW(self.window as Handle, WM_RELAY_CLEAR, 0, 0) };
    }

    pub async fn close(&self) {
        let finished = self.finished.lock().unwrap().take();
        if let Some(finished) = finished {
            unsafe { PostMessageW(self.window as Handle, WM_CLOSE, 0, 0) };
            // Do not block client shutdown on another program releasing its
            // clipboard lock. The retired STA owns cleanup until it succeeds.
            let _ =
                tokio::time::timeout(OPERATION_TIMEOUT + Duration::from_secs(1), finished).await;
        }
    }
}

impl Drop for RelayHost {
    fn drop(&mut self) {
        if self.finished.get_mut().unwrap().is_some() {
            unsafe { PostMessageW(self.window as Handle, WM_CLOSE, 0, 0) };
        }
    }
}

pub(crate) fn capability() -> ClipboardCapability {
    match interactive() {
        Ok(()) => available_capability(),
        Err(error) => {
            ClipboardCapability::unavailable("windows/delayed-unicode", error.to_string())
        }
    }
}

pub(crate) async fn current_capability() -> ClipboardCapability {
    if let Err(error) = interactive() {
        return ClipboardCapability::unavailable("windows/delayed-unicode", error.to_string());
    }
    match tokio::task::spawn_blocking(|| ClipboardGuard::open(null_mut()).map(drop)).await {
        Ok(Ok(())) => available_capability(),
        _ => ClipboardCapability::unavailable(
            "windows/delayed-unicode",
            ClipboardError::Unavailable.to_string(),
        ),
    }
}

fn available_capability() -> ClipboardCapability {
    ClipboardCapability::with_formats(
        "windows/delayed-unicode",
        &FormatIds::register().available(),
    )
}

fn available(format: u32) -> bool {
    format != 0 && unsafe { IsClipboardFormatAvailable(format) } != 0
}

/// Copies pasteable text without publishing it to MioCube or Windows clipboard history/sync.
#[cfg(windows)]
pub fn copy_local_only_secret_text(text: &str) -> Result<(), ClipboardError> {
    interactive()?;
    let exclusion = ExclusionFormats::register();
    let markers = [
        (exclusion.monitor, 1u32),
        (exclusion.miocube_secret, 1),
        (
            unsafe {
                RegisterClipboardFormatW(
                    ::windows::core::w!("CanIncludeInClipboardHistory").as_ptr(),
                )
            },
            0,
        ),
        (
            unsafe {
                RegisterClipboardFormatW(
                    ::windows::core::w!("CanUploadClipboardDataToCloud").as_ptr(),
                )
            },
            0,
        ),
        (
            unsafe {
                RegisterClipboardFormatW(::windows::core::w!("CanUploadToCloudClipboard").as_ptr())
            },
            0,
        ),
    ];
    if markers.iter().any(|(format, _)| *format == 0) {
        return Err(ClipboardError::Write);
    }

    struct OwnerWindow(Handle);
    impl Drop for OwnerWindow {
        fn drop(&mut self) {
            unsafe { DestroyWindow(self.0) };
        }
    }

    // EmptyClipboard needs an actual window to become the clipboard owner.
    // Use an invisible system-class window; all formats are rendered eagerly.
    let owner = unsafe {
        CreateWindowExW(
            0,
            ::windows::core::w!("Static").as_ptr(),
            std::ptr::null(),
            0,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
        )
    };
    if owner.is_null() {
        return Err(ClipboardError::Unavailable);
    }
    let owner = OwnerWindow(owner);
    let _guard = ClipboardGuard::open(owner.0)?;
    if unsafe { EmptyClipboard() } == 0 {
        return Err(ClipboardError::Write);
    }
    for (format, value) in markers {
        // Never install the text if any of its exclusion formats failed.
        write_global(format, &value.to_le_bytes())?;
    }
    let mut utf16 =
        zeroize::Zeroizing::new(Vec::with_capacity((text.encode_utf16().count() + 1) * 2));
    for unit in text.encode_utf16().chain(Some(0)) {
        utf16.extend_from_slice(&unit.to_le_bytes());
    }
    write_global(UNICODE_TEXT, &utf16)
}

fn desktop_name(handle: Handle) -> Option<Vec<u16>> {
    let mut name = [0u16; 256];
    let mut needed = 0;
    // UOI_NAME; the bounded name contains no clipboard/business data.
    let result =
        unsafe { GetUserObjectInformationW(handle, 2, name.as_mut_ptr().cast(), 512, &mut needed) };
    if result == 0 || needed as usize > std::mem::size_of_val(&name) {
        return None;
    }
    Some(name.into_iter().take_while(|unit| *unit != 0).collect())
}
fn interactive() -> Result<(), ClipboardError> {
    let mut session_id = 0;
    if unsafe { ProcessIdToSessionId(std::process::id(), &mut session_id) }.is_err()
        || session_id == 0
    {
        return Err(ClipboardError::Unavailable);
    }
    let mut flags = UserFlags {
        inherit: 0,
        reserved: 0,
        flags: 0,
    };
    let mut needed = 0;
    unsafe {
        let station = GetProcessWindowStation();
        if station.is_null()
            || GetUserObjectInformationW(
                station,
                1,
                (&mut flags as *mut UserFlags).cast(),
                std::mem::size_of::<UserFlags>() as u32,
                &mut needed,
            ) == 0
            || flags.flags & 1 == 0
        {
            return Err(ClipboardError::Unavailable);
        }
        let input = OpenInputDesktop(0, 0, 1); // DESKTOP_READOBJECTS
        if input.is_null() {
            return Err(ClipboardError::Unavailable);
        }
        let current = GetThreadDesktop(GetCurrentThreadId());
        let input_name = desktop_name(input);
        let current_name = desktop_name(current);
        CloseDesktop(input);
        if input_name.is_none() || input_name != current_name {
            return Err(ClipboardError::Unavailable);
        }
    }
    Ok(())
}

fn read_unicode() -> Result<String, ClipboardError> {
    unsafe {
        if IsClipboardFormatAvailable(UNICODE_TEXT) == 0 {
            return Err(ClipboardError::Gone);
        }
        let memory = GetClipboardData(UNICODE_TEXT);
        if memory.is_null() {
            return Err(ClipboardError::Read);
        }
        // GlobalSize includes possible allocator padding. Limit the search
        // to a whole UTF-16 text value and its terminator, not the allocation.
        let allocated_units = GlobalSize(memory) / 2;
        let pointer = GlobalLock(memory);
        if pointer.is_null() {
            return Err(ClipboardError::Read);
        }
        let units = std::slice::from_raw_parts(
            pointer.cast::<u16>(),
            allocated_units.min(MAX_TEXT_BYTES + 1),
        );
        let missing_terminator = if allocated_units > MAX_TEXT_BYTES {
            ClipboardError::TooLarge
        } else {
            ClipboardError::Read
        };
        let result = units
            .iter()
            .position(|unit| *unit == 0)
            .ok_or(missing_terminator)
            .and_then(|length| {
                String::from_utf16(&units[..length]).map_err(|_| ClipboardError::Read)
            });
        GlobalUnlock(memory);
        let text = result?;
        if text.len() > MAX_TEXT_BYTES {
            return Err(ClipboardError::TooLarge);
        }
        Ok(text)
    }
}
fn write_global(format: u32, bytes: &[u8]) -> Result<(), ClipboardError> {
    unsafe {
        let memory = GlobalAlloc(2, bytes.len()); // GMEM_MOVEABLE
        if memory.is_null() {
            return Err(ClipboardError::Write);
        }
        let pointer = GlobalLock(memory);
        if pointer.is_null() {
            GlobalFree(memory);
            return Err(ClipboardError::Write);
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), pointer.cast::<u8>(), bytes.len());
        GlobalUnlock(memory);
        if SetClipboardData(format, memory).is_null() {
            // Ownership did not transfer to Windows. Wipe our initialized copy.
            let pointer = GlobalLock(memory);
            if !pointer.is_null() {
                zeroize::Zeroize::zeroize(std::slice::from_raw_parts_mut(
                    pointer.cast::<u8>(),
                    bytes.len(),
                ));
                GlobalUnlock(memory);
            }
            GlobalFree(memory);
            return Err(ClipboardError::Write);
        }
        // The system owns memory after successful SetClipboardData.
    }
    Ok(())
}

fn read_global<T>(
    format: u32,
    limit: usize,
    read: impl FnOnce(&[u8]) -> Result<T, ClipboardError>,
) -> Result<T, ClipboardError> {
    if !available(format) {
        return Err(ClipboardError::Unsupported);
    }
    unsafe {
        let memory = GetClipboardData(format);
        if memory.is_null() {
            return Err(ClipboardError::Read);
        }
        let len = GlobalSize(memory).min(limit);
        let pointer = GlobalLock(memory);
        if pointer.is_null() {
            return Err(ClipboardError::Read);
        }
        let result = read(std::slice::from_raw_parts(pointer.cast::<u8>(), len));
        GlobalUnlock(memory);
        result
    }
}

fn read_image(png: u32) -> Result<Vec<u8>, ClipboardError> {
    let mut last_error = ClipboardError::Unsupported;
    for id in [png, DIB_V5, DIB].into_iter().filter(|id| available(*id)) {
        let body = if id == png {
            read_global(id, MAX_PNG_BYTES, image::read_png)
        } else {
            read_global(id, image::MAX_DIB_BYTES, image::dib_to_png)
        };
        match body {
            Ok(bytes) => return Ok(bytes),
            Err(error) => last_error = error,
        }
    }
    Err(last_error)
}

fn read_hdrop() -> Result<Vec<PathBuf>, ClipboardError> {
    if !available(CF_HDROP) {
        return Err(ClipboardError::Gone);
    }
    unsafe {
        let handle = GetClipboardData(CF_HDROP);
        if handle.is_null() {
            return Err(ClipboardError::Read);
        }
        let hdrop = HDROP(handle);
        let count = DragQueryFileW(hdrop, u32::MAX, None);
        if count == 0 {
            return Err(ClipboardError::Gone);
        }
        if count as usize > crate::clipboard::MAX_FILE_SELECTION_ENTRIES {
            return Err(ClipboardError::RepresentationTooLarge);
        }
        let mut paths = Vec::with_capacity(count as usize);
        for index in 0..count {
            let len = DragQueryFileW(hdrop, index, None);
            if len == 0 {
                return Err(ClipboardError::Read);
            }
            let mut buf = vec![0u16; len as usize + 1];
            let written = DragQueryFileW(hdrop, index, Some(&mut buf));
            if written == 0 {
                return Err(ClipboardError::Read);
            }
            let path = PathBuf::from(OsString::from_wide(&buf[..written as usize]));
            if !path.is_absolute() {
                return Err(ClipboardError::SourceUnavailable);
            }
            paths.push(path);
        }
        Ok(paths)
    }
}

#[cfg(test)]
mod exclusion_tests {
    use super::*;

    #[test]
    fn either_marker_suppresses_every_format_in_observation_and_reads() {
        let formats = FormatIds {
            html: 0xc000,
            rtf: 0xc001,
            png: 0xc002,
            exclusion: ExclusionFormats {
                monitor: 0xc003,
                miocube_secret: 0xc004,
            },
        };
        let ordinary = [UNICODE_TEXT, formats.html, formats.png];
        assert_eq!(
            formats.observed_with(|id| ordinary.contains(&id)),
            [Format::HtmlFragment, Format::ImagePng, Format::PlainUtf8]
        );
        for marker in [formats.exclusion.monitor, formats.exclusion.miocube_secret] {
            let present = |id| id == marker || id == CF_HDROP || ordinary.contains(&id);
            assert!(formats.observed_with(present).is_empty());
            assert!(matches!(
                formats.exclusion.require_shareable(present),
                Err(ClipboardError::Gone)
            ));
        }
        assert!(formats.exclusion.require_shareable(|_| false).is_ok());
    }

    #[test]
    fn unavailable_marker_registration_fails_closed() {
        assert!(matches!(
            ExclusionFormats {
                monitor: 0,
                miocube_secret: 0xc004
            }
            .require_shareable(|_| false),
            Err(ClipboardError::Gone)
        ));
    }
}

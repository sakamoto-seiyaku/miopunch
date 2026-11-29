//! Win32 clipboard owner on the interactive desktop.
use super::*;
use crate::clipboard::{MAX_TEXT_BYTES, OPERATION_TIMEOUT};
use std::{
    cell::{Cell, RefCell},
    ffi::c_void,
    ptr::null_mut,
    sync::mpsc::{Receiver, SyncSender, sync_channel},
    thread::{self, JoinHandle},
    time::Duration,
};

type Handle = *mut c_void;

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
    fn GetClipboardSequenceNumber() -> u32;
    fn OpenClipboard(window: Handle) -> i32;
    fn CloseClipboard() -> i32;
    fn EmptyClipboard() -> i32;
    fn IsClipboardFormatAvailable(format: u32) -> i32;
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
const WM_DESTROY: u32 = 0x0002;
const WM_CLOSE: u32 = 0x0010;
const WM_TIMER: u32 = 0x0113;
const WM_RENDERFORMAT: u32 = 0x0305;
const WM_RENDERALLFORMATS: u32 = 0x0306;
const WM_DESTROYCLIPBOARD: u32 = 0x0307;
const WM_CLIPBOARDUPDATE: u32 = 0x031d;
const WM_RELAY_COMMAND: u32 = 0x8000;

struct ClipboardGuard;
impl ClipboardGuard {
    fn open(window: Handle) -> Result<Self, ClipboardError> {
        interactive()?;
        for _ in 0..10 {
            if unsafe { OpenClipboard(window) } != 0 {
                return Ok(Self);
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

#[derive(Clone, Copy, Eq, PartialEq)]
struct Identity {
    owner: usize,
    sequence: u32,
}

fn identity() -> Identity {
    unsafe {
        Identity {
            owner: GetClipboardOwner() as usize,
            sequence: GetClipboardSequenceNumber(),
        }
    }
}

#[derive(Clone, Copy)]
struct Observation {
    snapshot: Snapshot,
    identity: Identity,
}

enum Command {
    Read(SourceRead, oneshot::Sender<Result<String, ClipboardError>>),
    Install(
        Arc<DelayedEntry>,
        HostRevision,
        oneshot::Sender<Result<(), ClipboardError>>,
    ),
}

struct Window {
    commands: Receiver<Command>,
    wake: Arc<tokio::sync::Notify>,
    requests: mpsc::Sender<RenderRequest>,
    changes: watch::Sender<Snapshot>,
    observed: Arc<Mutex<Observation>>,
    installed: RefCell<Option<(Arc<DelayedEntry>, bool)>>,
    reader_rendered: Cell<Option<Identity>>,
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
            WM_RENDERFORMAT => {
                if wparam == UNICODE_TEXT as usize {
                    owner.render(window);
                }
            }
            WM_RENDERALLFORMATS => owner.render_all(window),
            WM_DESTROYCLIPBOARD => owner.lost_owner(),
            WM_TIMER => owner.discard_retired(window),
            WM_CLOSE => unsafe { PostQuitMessage(0) },
            WM_DESTROY => unsafe { PostQuitMessage(0) },
            _ => return unsafe { DefWindowProcW(window, message, wparam, lparam) },
        }
        0
    } else {
        unsafe { DefWindowProcW(window, message, wparam, lparam) }
    }
}

impl Window {
    fn observe(&self, window: Handle, identity: Identity) -> Snapshot {
        let mut observed = self.observed.lock().unwrap();
        let snapshot = Snapshot {
            revision: HostRevision(observed.snapshot.revision.0.wrapping_add(1)),
            text: unsafe { IsClipboardFormatAvailable(UNICODE_TEXT) } != 0,
            owned: identity.owner == window as usize,
        };
        *observed = Observation { snapshot, identity };
        snapshot
    }

    fn clipboard_changed(&self, window: Handle) {
        let current = identity();
        if current.owner == window as usize {
            let mut observed = self.observed.lock().unwrap();
            observed.identity = current;
            return;
        }
        if self.reader_rendered.take() == Some(current) {
            return;
        }
        self.lost_owner();
        let snapshot = self.observe(window, current);
        self.changes.send_replace(snapshot);
    }

    fn check_revision(&self, revision: HostRevision) -> Result<Snapshot, ClipboardError> {
        let observed = *self.observed.lock().unwrap();
        if observed.snapshot.revision != revision || observed.identity != identity() {
            return Err(ClipboardError::SnapshotChanged);
        }
        Ok(observed.snapshot)
    }

    fn read_if_current(
        &self,
        window: Handle,
        request: SourceRead,
    ) -> Result<String, ClipboardError> {
        let _guard = ClipboardGuard::open(window)?;
        let expected = self.check_revision(request.revision)?;
        if expected.owned || !expected.text {
            return Err(ClipboardError::Gone);
        }
        let before = identity();
        // A delayed source app may block inside GetClipboardData. Start the
        // read under current authority, then release the permit before Win32.
        request.authorize()?;
        let result = read_unicode();
        let after = identity();
        // GetClipboardData may ask the original application to materialize an
        // advertised format. The reader owns this transaction across both checks.
        if after != before {
            self.observed.lock().unwrap().identity = after;
            self.reader_rendered.set(Some(after));
        }
        result
    }

    fn install(
        &self,
        window: Handle,
        delayed: Arc<DelayedEntry>,
        expected: HostRevision,
    ) -> Result<(), ClipboardError> {
        let _guard = ClipboardGuard::open(window)?;
        self.check_revision(expected)?;
        delayed.apply(|| {
            if unsafe { EmptyClipboard() } == 0 {
                return Err(ClipboardError::Write);
            }
            unsafe { SetClipboardData(UNICODE_TEXT, null_mut()) };
            let current = identity();
            if current.owner != window as usize
                || unsafe { IsClipboardFormatAvailable(UNICODE_TEXT) } == 0
            {
                return Err(ClipboardError::Write);
            }
            let mut observed = self.observed.lock().unwrap();
            observed.snapshot.owned = true;
            observed.snapshot.text = true;
            observed.identity = current;
            Ok(())
        })?;
        self.installed.replace(Some((delayed, false)));
        Ok(())
    }

    fn commands(&self, window: Handle) {
        while let Ok(command) = self.commands.try_recv() {
            match command {
                Command::Read(request, reply) if !reply.is_closed() => {
                    let _ = reply.send(self.read_if_current(window, request));
                }
                Command::Install(entry, expected, reply) if !reply.is_closed() => {
                    let _ = reply.send(self.install(window, entry, expected));
                }
                _ => {}
            }
        }
    }

    fn render(&self, window: Handle) {
        let Some((entry, false)) = self.installed.borrow().clone() else {
            return;
        };
        let result = self.render_entry(window, &entry);
        match result {
            Ok(()) => {
                self.installed.replace(Some((entry, true)));
            }
            Err(
                ClipboardError::Gone
                | ClipboardError::Denied
                | ClipboardError::Disabled
                | ClipboardError::Unsupported
                | ClipboardError::SnapshotChanged,
            ) => entry.retire(),
            Err(_) => {}
        }
        (self.rendered)(result);
    }

    fn render_entry(
        &self,
        window: Handle,
        entry: &Arc<DelayedEntry>,
    ) -> Result<(), ClipboardError> {
        entry.apply(|| Ok(()))?;
        let deadline = entry.deadline().min(Instant::now() + OPERATION_TIMEOUT);
        let (reply, result) = oneshot::channel();
        self.requests
            .try_send(RenderRequest {
                entry: entry.clone(),
                deadline,
                reply,
            })
            .map_err(|_| ClipboardError::Busy)?;
        let text = self.tokio.block_on(async {
            tokio::select! {
                biased;
                _ = entry.cancel.cancelled() => Err(ClipboardError::Gone),
                answer = tokio::time::timeout_at(deadline.into(), result) => {
                    answer.map_err(|_| ClipboardError::Transport)?
                        .map_err(|_| ClipboardError::Stopped)?
                },
            }
        })?;
        entry.apply(|| {
            if unsafe { GetClipboardOwner() } != window {
                return Err(ClipboardError::Gone);
            }
            // WM_RENDERFORMAT is sent while the requesting process has the
            // clipboard open. Set the handle directly for that reader.
            write_unicode(&text)
        })
    }

    fn lost_owner(&self) {
        if let Some((entry, _)) = self.installed.take() {
            entry.retire();
        }
    }

    fn discard_retired(&self, window: Handle) {
        let Some((entry, false)) = self.installed.borrow().clone() else {
            return;
        };
        if entry.apply(|| Ok(())).is_err()
            && let Ok(_guard) = ClipboardGuard::open(window)
            && unsafe { GetClipboardOwner() } == window
        {
            unsafe { EmptyClipboard() };
        }
    }

    fn render_all(&self, window: Handle) {
        let Ok(_guard) = ClipboardGuard::open(window) else {
            return;
        };
        if unsafe { GetClipboardOwner() } == window {
            // Windows discards unrendered formats when the owner is destroyed.
            // Any previously materialized format is already owned by the OS.
            self.lost_owner();
        }
    }
}

fn pump(owner: &Window, startup: SyncSender<Result<usize, ClipboardError>>) {
    let result = (|| {
        interactive()?;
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
                .send_replace(owner.observe(window, identity()));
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
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl RelayHost {
    pub fn start(
        requests: mpsc::Sender<RenderRequest>,
        wake: Arc<tokio::sync::Notify>,
        rendered: Arc<dyn Fn(Result<(), ClipboardError>) + Send + Sync>,
    ) -> Result<(Arc<Self>, watch::Receiver<Snapshot>), ClipboardError> {
        let snapshot = Snapshot {
            revision: HostRevision(0),
            text: false,
            owned: false,
        };
        let (changes, observer) = watch::channel(snapshot);
        let (commands, receiver) = sync_channel(16);
        let observed = Arc::new(Mutex::new(Observation {
            snapshot,
            identity: identity(),
        }));
        let owner = Window {
            commands: receiver,
            wake,
            requests,
            changes,
            observed: observed.clone(),
            installed: RefCell::new(None),
            reader_rendered: Cell::new(None),
            tokio: tokio::runtime::Handle::current(),
            rendered,
        };
        let (ready, startup) = sync_channel(1);
        let thread = thread::Builder::new()
            .name("miocube-clipboard".into())
            .spawn(move || pump(&owner, ready))
            .map_err(|_| ClipboardError::Unavailable)?;
        match startup.recv().unwrap_or(Err(ClipboardError::Unavailable)) {
            Ok(window) => Ok((
                Arc::new(Self {
                    window,
                    commands,
                    observed,
                    thread: Mutex::new(Some(thread)),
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
        self.observed.lock().unwrap().snapshot
    }

    pub fn still_current(&self, revision: HostRevision) -> bool {
        let current = *self.observed.lock().unwrap();
        !current.snapshot.owned
            && current.snapshot.revision == revision
            && current.identity == identity()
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

    pub async fn read_if_current(&self, request: SourceRead) -> Result<String, ClipboardError> {
        let (reply, result) = oneshot::channel();
        self.post(Command::Read(request, reply))?;
        result.await.map_err(|_| ClipboardError::Stopped)?
    }

    pub async fn install_delayed(
        &self,
        entry: Arc<DelayedEntry>,
        expected: HostRevision,
    ) -> Result<(), ClipboardError> {
        let (reply, result) = oneshot::channel();
        self.post(Command::Install(entry, expected, reply))?;
        result.await.map_err(|_| ClipboardError::Stopped)?
    }

    pub async fn close(&self) {
        let thread = self.thread.lock().unwrap().take();
        if let Some(thread) = thread {
            unsafe { PostMessageW(self.window as Handle, WM_CLOSE, 0, 0) };
            let _ = tokio::task::spawn_blocking(move || thread.join()).await;
        }
    }
}

impl Drop for RelayHost {
    fn drop(&mut self) {
        if self.thread.get_mut().unwrap().is_some() {
            unsafe { PostMessageW(self.window as Handle, WM_CLOSE, 0, 0) };
        }
    }
}

pub(crate) fn capability() -> ClipboardCapability {
    match interactive() {
        Ok(()) => ClipboardCapability::available("windows/delayed-unicode"),
        Err(error) => {
            ClipboardCapability::unavailable("windows/delayed-unicode", error.to_string())
        }
    }
}

pub(crate) async fn current_capability() -> ClipboardCapability {
    match tokio::task::spawn_blocking(|| ClipboardGuard::open(null_mut()).map(drop)).await {
        Ok(Ok(())) => ClipboardCapability::available("windows/delayed-unicode"),
        _ => ClipboardCapability::unavailable(
            "windows/delayed-unicode",
            ClipboardError::Unavailable.to_string(),
        ),
    }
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
fn write_unicode(text: &str) -> Result<(), ClipboardError> {
    clipboard::validate_text(text)?;
    let units: Vec<_> = text.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let memory = GlobalAlloc(2, units.len() * 2); // GMEM_MOVEABLE
        if memory.is_null() {
            return Err(ClipboardError::Write);
        }
        let pointer = GlobalLock(memory);
        if pointer.is_null() {
            GlobalFree(memory);
            return Err(ClipboardError::Write);
        }
        std::ptr::copy_nonoverlapping(units.as_ptr(), pointer.cast::<u16>(), units.len());
        GlobalUnlock(memory);
        if SetClipboardData(UNICODE_TEXT, memory).is_null() {
            GlobalFree(memory);
            return Err(ClipboardError::Write);
        }
        // The system owns memory after successful SetClipboardData.
    }
    Ok(())
}

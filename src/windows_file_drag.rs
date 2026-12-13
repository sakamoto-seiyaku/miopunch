//! Windows owns both sides of an Explorer gesture. Only an OLE file offer at an
//! arranged edge can hand off a held button. The receiver chooses its own path.
use std::{
    cell::Cell,
    ffi::OsString,
    os::windows::ffi::OsStringExt,
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc as std_mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use tokio_util::sync::CancellationToken;
use windows::{
    Win32::{
        Foundation::{HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, POINTL, WAIT_FAILED, WPARAM},
        Graphics::Gdi::{COLOR_WINDOW, GetSysColorBrush},
        System::{
            Com::{DVASPECT_CONTENT, FORMATETC, IDataObject, STGMEDIUM, TYMED_HGLOBAL},
            Ole::{
                CF_HDROP, DROPEFFECT, DROPEFFECT_NONE, IDropTarget, IDropTarget_Impl,
                OleInitialize, OleUninitialize, RegisterDragDrop, ReleaseStgMedium, RevokeDragDrop,
            },
            SystemServices::MODIFIERKEYS_FLAGS,
            Threading::GetCurrentThreadId,
        },
        UI::{
            Shell::{DragQueryFileW, HDROP},
            WindowsAndMessaging::{
                CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, HTCLIENT,
                LWA_ALPHA, MSG, MsgWaitForMultipleObjects, PM_NOREMOVE, PM_REMOVE, PeekMessageW,
                QS_ALLINPUT, RegisterClassW, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOSIZE,
                SWP_NOZORDER, SetLayeredWindowAttributes, SetWindowPos, ShowWindow,
                TranslateMessage, UnregisterClassW, WM_NCHITTEST, WM_QUIT, WNDCLASSW,
                WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
            },
        },
    },
    core::{PCWSTR, Ref, Result, implement, w},
};
use windows_sys::Win32::{
    Foundation::CloseHandle,
    System::{
        LibraryLoader::GetModuleHandleW,
        Threading::{CreateEventW, INFINITE, SetEvent},
    },
    UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON},
};

use crate::{
    desktop_input::Point,
    native_desktop_input::{
        Capture, CaptureQueue, DRAG_EDGE_RADIUS, SELECTION_METADATA_LIMIT, drag_root_minimum,
    },
};

mod explorer;
mod incoming;
pub(crate) use incoming::Incoming;

struct Apartment;
impl Apartment {
    fn open() -> Result<Self> {
        unsafe {
            OleInitialize(None)?;
        }
        Ok(Self)
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { OleUninitialize() };
    }
}

struct EdgeClass {
    name: Vec<u16>,
    instance: HINSTANCE,
}

impl EdgeClass {
    fn register(thread_id: u32) -> Result<Self> {
        let name: Vec<_> = format!("MioCubeDragEdge-{thread_id}")
            .encode_utf16()
            .chain([0])
            .collect();
        let instance = unsafe { GetModuleHandleW(std::ptr::null()) };
        if instance.is_null() {
            return Err(windows::core::Error::from_thread());
        }
        let instance = HINSTANCE(instance);
        let class = WNDCLASSW {
            lpfnWndProc: Some(edge_window_proc),
            hInstance: instance,
            hbrBackground: unsafe { GetSysColorBrush(COLOR_WINDOW) },
            lpszClassName: PCWSTR(name.as_ptr()),
            ..Default::default()
        };
        if unsafe { RegisterClassW(&class) } == 0 {
            return Err(windows::core::Error::from_thread());
        }
        Ok(Self { name, instance })
    }
}

impl Drop for EdgeClass {
    fn drop(&mut self) {
        unsafe {
            let _ = UnregisterClassW(PCWSTR(self.name.as_ptr()), Some(self.instance));
        }
    }
}

unsafe extern "system" fn edge_window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_NCHITTEST {
        return LRESULT(HTCLIENT as isize);
    }
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

#[derive(Clone)]
struct DesiredEdge {
    point: Point,
    delta: Point,
    gesture: Arc<CancellationToken>,
}

struct EdgeWindow {
    window: HWND,
    point: Point,
    delta: Rc<Cell<Point>>,
    gesture: Arc<CancellationToken>,
    live: Rc<Cell<bool>>,
    over: Rc<Cell<bool>>,
}

impl EdgeWindow {
    fn open(class: &EdgeClass, edge: DesiredEdge, events: Arc<CaptureQueue>) -> Result<Self> {
        // Match the native arm's physical-pixel tolerance without activating
        // or obscuring Explorer's source window.
        let point = edge.point;
        let side = DRAG_EDGE_RADIUS * 2 + 1;
        let window = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_LAYERED,
                PCWSTR(class.name.as_ptr()),
                w!("MioCube Drag Edge"),
                WS_POPUP,
                point.x - DRAG_EDGE_RADIUS,
                point.y - DRAG_EDGE_RADIUS,
                side,
                side,
                None,
                None,
                Some(class.instance),
                None,
            )?
        };
        let delta = Rc::new(Cell::new(edge.delta));
        let live = Rc::new(Cell::new(false));
        let over = Rc::new(Cell::new(false));
        let target: IDropTarget = EdgeTarget {
            events,
            delta: delta.clone(),
            gesture: edge.gesture.clone(),
            live: live.clone(),
            over: over.clone(),
            reading: Cell::new(false),
        }
        .into();
        let registered = unsafe {
            SetLayeredWindowAttributes(window, Default::default(), 1, LWA_ALPHA)
                .and_then(|_| RegisterDragDrop(window, &target))
        };
        if let Err(error) = registered {
            unsafe {
                let _ = DestroyWindow(window);
            }
            return Err(error);
        }
        unsafe {
            let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
        }
        Ok(Self {
            window,
            point,
            delta,
            gesture: edge.gesture,
            live,
            over,
        })
    }

    fn reposition(&mut self, edge: &DesiredEdge) -> Result<()> {
        self.delta.set(edge.delta);
        if self.point != edge.point {
            unsafe {
                SetWindowPos(
                    self.window,
                    None,
                    edge.point.x - DRAG_EDGE_RADIUS,
                    edge.point.y - DRAG_EDGE_RADIUS,
                    0,
                    0,
                    SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOZORDER,
                )?;
            }
            self.point = edge.point;
        }
        Ok(())
    }
}

impl Drop for EdgeWindow {
    fn drop(&mut self) {
        self.gesture.cancel();
        unsafe {
            let _ = RevokeDragDrop(self.window);
            let _ = DestroyWindow(self.window);
        }
    }
}

struct StgMediumGuard(STGMEDIUM);

impl Drop for StgMediumGuard {
    fn drop(&mut self) {
        unsafe {
            ReleaseStgMedium(&mut self.0);
        }
    }
}

fn dragged_files(data: &IDataObject) -> Option<Vec<PathBuf>> {
    let format = FORMATETC {
        cfFormat: CF_HDROP.0,
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
        ..Default::default()
    };
    // The medium belongs to this GetData call; the shell continues to own the
    // drag. Read only its names, then release it exactly once on every exit path.
    unsafe {
        let medium = StgMediumGuard(data.GetData(&format).ok()?);
        if medium.0.tymed != TYMED_HGLOBAL.0 as u32 {
            return None;
        }
        let hglobal = medium.0.u.hGlobal;
        if hglobal.0.is_null() {
            return None;
        }
        let drop = HDROP(hglobal.0);
        let count = DragQueryFileW(drop, u32::MAX, None);
        let mut budget = SELECTION_METADATA_LIMIT - br#"{"items":[]}"#.len();
        if count == 0 || count as usize > budget / drag_root_minimum("x") {
            return None;
        }
        let paths = (0..count)
            .map(|index| {
                let len = DragQueryFileW(drop, index, None) as usize;
                if !(1..=32767).contains(&len) {
                    return None;
                }
                let mut name = vec![0; len + 1];
                (len > 0 && DragQueryFileW(drop, index, Some(&mut name)) as usize == len)
                    .then(|| PathBuf::from(OsString::from_wide(&name[..len])))
                    .filter(|p| p.is_absolute())
                    .and_then(|path| {
                        let name = path.file_name()?.to_str()?;
                        budget = budget
                            .checked_sub(drag_root_minimum(name) + usize::from(index != 0))?;
                        Some(path)
                    })
            })
            .collect::<Option<Vec<_>>>();
        paths.filter(|p| !p.is_empty())
    }
}

#[implement(IDropTarget, Agile = false)]
struct EdgeTarget {
    events: Arc<CaptureQueue>,
    delta: Rc<Cell<Point>>,
    gesture: Arc<CancellationToken>,
    live: Rc<Cell<bool>>,
    over: Rc<Cell<bool>>,
    reading: Cell<bool>,
}

impl IDropTarget_Impl for EdgeTarget_Impl {
    fn DragEnter(
        &self,
        data: Ref<IDataObject>,
        _: MODIFIERKEYS_FLAGS,
        at: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> Result<()> {
        self.over.set(true);
        // GetData can pump COM; never publish an offer invalidated while it ran.
        if !self.live.get()
            && !self.gesture.is_cancelled()
            && !self.reading.get()
            && crate::windows_desktop_input::interactive()
        {
            self.reading.set(true);
            let paths = data.as_ref().and_then(dragged_files);
            self.reading.set(false);
            if let Some(paths) = paths
                && !self.gesture.is_cancelled()
                && crate::windows_desktop_input::interactive()
            {
                self.live.set(self.events.push(Capture::FileDrag {
                    cursor: Point::new(at.x, at.y),
                    delta: self.delta.get(),
                    source: crate::native_desktop_input::FileDragSource::LocalPaths(paths),
                    live: self.gesture.as_ref().clone(),
                }));
            }
        }
        // Explorer must never copy or move the original into the edge window.
        if !effect.is_null() {
            unsafe { *effect = DROPEFFECT_NONE }
        }
        Ok(())
    }
    fn DragOver(&self, _: MODIFIERKEYS_FLAGS, _: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        if !effect.is_null() {
            unsafe { *effect = DROPEFFECT_NONE }
        }
        Ok(())
    }
    fn DragLeave(&self) -> Result<()> {
        // OLE may leave/reenter as a target moves under a held pointer. Only
        // the gesture owner (or button-up fallback) invalidates its offer.
        self.over.set(false);
        Ok(())
    }
    fn Drop(
        &self,
        _: Ref<IDataObject>,
        _: MODIFIERKEYS_FLAGS,
        _: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> Result<()> {
        if !effect.is_null() {
            unsafe { *effect = DROPEFFECT_NONE }
        }
        self.DragLeave()
    }
}

// An auto-reset event survives a full message queue and a wake just
// before the STA parks. Both the waiter and the sender own the handle.
struct EdgeWake(HANDLE);

unsafe impl Send for EdgeWake {}
unsafe impl Sync for EdgeWake {}

impl EdgeWake {
    fn new() -> std::io::Result<Self> {
        let handle = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self(HANDLE(handle)))
    }

    fn signal(&self) {
        unsafe {
            SetEvent(self.0.0);
        }
    }
}

impl Drop for EdgeWake {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0.0);
        }
    }
}

const PUMP_WAKE_MS: u32 = 50;

fn mark_update(pending: &AtomicBool) -> bool {
    !pending.swap(true, Ordering::AcqRel)
}

/// Dedicated STA Win32 message-pump thread that hosts the Explorer edge
/// `IDropTarget` window, separate from the low-level input hook pump.
pub(crate) struct EdgeTargetThread {
    wake: Arc<EdgeWake>,
    edge: Arc<Mutex<Option<DesiredEdge>>>,
    stopping: Arc<AtomicBool>,
    pending: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
}

impl EdgeTargetThread {
    pub(crate) fn start(events: Arc<CaptureQueue>) -> std::io::Result<Self> {
        let edge: Arc<Mutex<Option<DesiredEdge>>> = Arc::new(Mutex::new(None));
        let thread_edge = edge.clone();
        let stopping = Arc::new(AtomicBool::new(false));
        let thread_stopping = stopping.clone();
        let pending = Arc::new(AtomicBool::new(false));
        let thread_pending = pending.clone();
        let wake = Arc::new(EdgeWake::new()?);
        let thread_wake = wake.clone();
        let (ready_tx, ready_rx) = std_mpsc::sync_channel::<std::io::Result<()>>(0);
        let join = thread::Builder::new()
            .name("miocube-drag-edge".into())
            .spawn(move || {
                let _dpi = match crate::windows_desktop_input::PhysicalPixels::enter() {
                    Ok(dpi) => dpi,
                    Err(error) => {
                        let _ = ready_tx.send(Err(error));
                        return;
                    }
                };
                let tid = unsafe { GetCurrentThreadId() };
                let (class, _apartment) = match EdgeClass::register(tid)
                    .and_then(|class| Ok((class, Apartment::open()?)))
                {
                    Ok(setup) => setup,
                    Err(error) => {
                        let _ = ready_tx.send(Err(std::io::Error::other(error.to_string())));
                        return;
                    }
                };
                // Force creation of the thread message queue before signaling ready.
                let mut msg = MSG::default();
                unsafe {
                    let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
                }
                if ready_tx.send(Ok(())).is_err() {
                    return;
                }
                let mut window: Option<EdgeWindow> = None;
                let mut button_up_since = None;
                while !thread_stopping.load(Ordering::Acquire) {
                    let update = {
                        let edge = thread_edge.lock().unwrap_or_else(|e| e.into_inner());
                        thread_pending
                            .swap(false, Ordering::AcqRel)
                            .then(|| edge.clone())
                    };
                    if let Some(desired) = update {
                        if let Some(desired) = desired.filter(|edge| !edge.gesture.is_cancelled()) {
                            let result = if let Some(existing) = window.as_mut()
                                && Arc::ptr_eq(&existing.gesture, &desired.gesture)
                            {
                                existing.reposition(&desired)
                            } else {
                                drop(window.take());
                                button_up_since = None;
                                EdgeWindow::open(&class, desired, events.clone())
                                    .map(|opened| window = Some(opened))
                            };
                            if let Err(error) = result {
                                eprintln!("could not update the Explorer edge target: {error}");
                            }
                        } else {
                            drop(window.take());
                            button_up_since = None;
                        }
                    }
                    // A stationary release may not produce another capture motion.
                    // Off the input desktop, zero from GetAsyncKeyState is not up.
                    if let Some(armed) = &window {
                        let known_up = crate::windows_desktop_input::interactive()
                            && unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON)) } >= 0;
                        if known_up && !(armed.live.get() && armed.over.get()) {
                            let since = button_up_since.get_or_insert_with(Instant::now);
                            if since.elapsed() >= Duration::from_millis(250) {
                                let mut edge =
                                    thread_edge.lock().unwrap_or_else(|e| e.into_inner());
                                if !thread_pending.load(Ordering::Acquire) {
                                    edge.take();
                                    drop(edge);
                                    drop(window.take());
                                    button_up_since = None;
                                }
                            }
                        } else {
                            button_up_since = None;
                        }
                    }
                    unsafe {
                        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                            if msg.message == WM_QUIT {
                                thread_stopping.store(true, Ordering::Release);
                                break;
                            }
                            if thread_stopping.load(Ordering::Acquire) {
                                break;
                            }
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                        if !thread_stopping.load(Ordering::Acquire)
                            && !thread_pending.load(Ordering::Acquire)
                        {
                            let timeout = if window.is_some() {
                                PUMP_WAKE_MS
                            } else {
                                INFINITE
                            };
                            if MsgWaitForMultipleObjects(
                                Some(&[thread_wake.0]),
                                false,
                                timeout,
                                QS_ALLINPUT,
                            ) == WAIT_FAILED
                            {
                                break;
                            }
                        }
                    }
                }
                drop(window);
            })?;
        ready_rx
            .recv_timeout(Duration::from_secs(2))
            .map_err(|error| {
                std::io::Error::other(format!("drag edge STA did not start: {error}"))
            })??;
        Ok(Self {
            wake,
            edge,
            stopping,
            pending,
            join: Some(join),
        })
    }

    pub(crate) fn arm(&self, cursor: Point, delta: Point) {
        self.set_edge(Some((cursor, delta)));
    }

    pub(crate) fn clear(&self) {
        self.set_edge(None);
    }

    fn set_edge(&self, desired: Option<(Point, Point)>) {
        let wake = {
            let mut edge = self.edge.lock().unwrap_or_else(|e| e.into_inner());
            match desired {
                Some((point, delta)) => {
                    let gesture = edge.as_ref().map_or_else(
                        || Arc::new(CancellationToken::new()),
                        |edge| edge.gesture.clone(),
                    );
                    *edge = Some(DesiredEdge {
                        point,
                        delta,
                        gesture,
                    });
                }
                None => {
                    if let Some(previous) = edge.take() {
                        previous.gesture.cancel();
                    }
                }
            }
            mark_update(&self.pending)
        };
        if wake {
            self.wake.signal();
        }
    }
}

impl Drop for EdgeTargetThread {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        self.clear();
        self.wake.signal();
        // A provider can be stuck in synchronous GetData. Its gesture is
        // already cancelled; don't wait for external COM on shutdown.
        if let Some(join) = self.join.take().filter(|join| join.is_finished()) {
            let _ = join.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edge_updates_coalesce_until_consumed() {
        let pending = AtomicBool::new(false);
        assert!(mark_update(&pending));
        assert!(!mark_update(&pending));
        assert!(pending.swap(false, Ordering::AcqRel));
        assert!(mark_update(&pending));
    }

    #[test]
    fn drag_leave_does_not_cancel_a_published_selection() {
        let gesture = Arc::new(CancellationToken::new());
        let target: IDropTarget = EdgeTarget {
            events: Arc::new(CaptureQueue::default()),
            delta: Rc::new(Cell::new(Point::default())),
            gesture: gesture.clone(),
            live: Rc::new(Cell::new(true)),
            over: Rc::new(Cell::new(true)),
            reading: Cell::new(false),
        }
        .into();
        unsafe { target.DragLeave().unwrap() };
        assert!(!gesture.is_cancelled());
    }
}

//! Windows owns both sides of an Explorer gesture. Only an OLE file offer at an
//! arranged edge can hand off a held button. The receiver chooses its own path.
use std::{
    cell::RefCell,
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
};

use tokio_util::sync::CancellationToken;
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, POINTL, WPARAM},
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
                CreateWindowExW, DestroyWindow, DispatchMessageW, LWA_ALPHA, MSG,
                MsgWaitForMultipleObjects, PM_NOREMOVE, PM_REMOVE, PeekMessageW,
                PostThreadMessageW, QS_ALLINPUT, SW_SHOWNOACTIVATE, SetLayeredWindowAttributes,
                ShowWindow, TranslateMessage, WM_APP, WM_QUIT, WS_EX_LAYERED, WS_EX_NOACTIVATE,
                WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
            },
        },
    },
    core::{Ref, Result, implement, w},
};

use crate::{
    desktop_input::Point,
    native_desktop_input::{Capture, CaptureQueue},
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

fn cancel_live(slot: &RefCell<Option<CancellationToken>>) {
    if let Some(token) = slot.borrow_mut().take() {
        token.cancel();
    }
}

struct EdgeWindow {
    window: HWND,
    point: Point,
    live: Rc<RefCell<Option<CancellationToken>>>,
    _apartment: Apartment,
}
impl EdgeWindow {
    fn open(point: Point, delta: Point, events: Arc<CaptureQueue>) -> Result<Self> {
        let apartment = Apartment::open()?;
        // This small target exists only while a left-button gesture reaches an
        // eligible screen edge. Keep the user's source window in the foreground.
        let window = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_LAYERED,
                w!("STATIC"),
                w!("MioCube"),
                WS_POPUP,
                point.x - 3,
                point.y - 3,
                7,
                7,
                None,
                None,
                None,
                None,
            )?
        };
        let live = Rc::new(RefCell::new(None));
        let target: IDropTarget = EdgeTarget {
            events,
            delta,
            live: live.clone(),
        }
        .into();
        let registered = unsafe {
            SetLayeredWindowAttributes(window, Default::default(), 1, LWA_ALPHA)
                .and_then(|_| RegisterDragDrop(window, &target))
        };
        if let Err(error) = registered {
            cancel_live(&live);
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
            live,
            _apartment: apartment,
        })
    }
}
impl Drop for EdgeWindow {
    fn drop(&mut self) {
        cancel_live(&self.live);
        unsafe {
            let _ = RevokeDragDrop(self.window);
            let _ = DestroyWindow(self.window);
        }
    }
}

thread_local! {
    static EDGE: RefCell<Option<EdgeWindow>> = const { RefCell::new(None) };
}
pub(crate) fn update_edge(edge: Option<(Point, Point)>, events: Arc<CaptureQueue>) {
    EDGE.with(|slot| {
        let Some((point, delta)) = edge else {
            slot.borrow_mut().take();
            return;
        };
        if slot.borrow().as_ref().is_some_and(|edge| {
            edge.point.x.abs_diff(point.x) <= 3 && edge.point.y.abs_diff(point.y) <= 3
        }) {
            return;
        }
        slot.borrow_mut().take();
        match EdgeWindow::open(point, delta, events) {
            Ok(window) => *slot.borrow_mut() = Some(window),
            Err(error) => eprintln!("could not register the Explorer edge target: {error}"),
        }
    });
}
pub(crate) fn close_edge() {
    EDGE.with(|slot| {
        slot.borrow_mut().take();
    });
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
        if count == 0 {
            return None;
        }
        let paths = (0..count)
            .map(|index| {
                let len = DragQueryFileW(drop, index, None) as usize;
                let mut name = vec![0; len + 1];
                (len > 0 && DragQueryFileW(drop, index, Some(&mut name)) as usize == len)
                    .then(|| PathBuf::from(OsString::from_wide(&name[..len])))
                    .filter(|p| p.is_absolute())
            })
            .collect::<Option<Vec<_>>>();
        paths.filter(|p| !p.is_empty())
    }
}

#[implement(IDropTarget, Agile = false)]
struct EdgeTarget {
    events: Arc<CaptureQueue>,
    delta: Point,
    live: Rc<RefCell<Option<CancellationToken>>>,
}
impl Drop for EdgeTarget {
    fn drop(&mut self) {
        cancel_live(&self.live);
    }
}
impl IDropTarget_Impl for EdgeTarget_Impl {
    fn DragEnter(
        &self,
        data: Ref<IDataObject>,
        _: MODIFIERKEYS_FLAGS,
        at: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> Result<()> {
        self.DragLeave()?;
        if let Some(paths) = data.as_ref().and_then(dragged_files) {
            let live = CancellationToken::new();
            if self.events.push(Capture::FileDrag {
                cursor: Point::new(at.x, at.y),
                delta: self.delta,
                source: crate::native_desktop_input::FileDragSource::LocalPaths(paths),
                live: live.clone(),
            }) {
                self.live.borrow_mut().replace(live);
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
        cancel_live(&self.live);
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

const WM_COMPANION_EDGE_UPDATE: u32 = WM_APP + 0x41;
const PUMP_WAKE_MS: u32 = 50;

fn mark_update(pending: &AtomicBool) -> bool {
    !pending.swap(true, Ordering::AcqRel)
}

/// Dedicated STA Win32 message-pump thread that hosts the Explorer edge
/// `IDropTarget` window inside the Session N User Companion process.
pub(crate) struct EdgeTargetThread {
    thread_id: u32,
    edge: Arc<Mutex<Option<(Point, Point)>>>,
    stopping: Arc<AtomicBool>,
    pending: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
}

impl EdgeTargetThread {
    pub(crate) fn start(events: Arc<CaptureQueue>) -> std::io::Result<Self> {
        let edge: Arc<Mutex<Option<(Point, Point)>>> = Arc::new(Mutex::new(None));
        let thread_edge = edge.clone();
        let stopping = Arc::new(AtomicBool::new(false));
        let thread_stopping = stopping.clone();
        let pending = Arc::new(AtomicBool::new(false));
        let thread_pending = pending.clone();
        let (ready_tx, ready_rx) = std_mpsc::channel::<u32>();
        let join = thread::Builder::new()
            .name("miocube-companion-drag-edge".into())
            .spawn(move || {
                // Force creation of the thread message queue before signaling ready.
                let mut msg = MSG::default();
                unsafe {
                    let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
                }
                let tid = unsafe { GetCurrentThreadId() };
                let _ = ready_tx.send(tid);
                while !thread_stopping.load(Ordering::Acquire) {
                    if thread_pending.swap(false, Ordering::AcqRel) {
                        let desired = *thread_edge.lock().unwrap_or_else(|e| e.into_inner());
                        update_edge(desired, events.clone());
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
                            if msg.message != WM_COMPANION_EDGE_UPDATE {
                                let _ = TranslateMessage(&msg);
                                DispatchMessageW(&msg);
                            }
                        }
                        if !thread_stopping.load(Ordering::Acquire)
                            && !thread_pending.load(Ordering::Acquire)
                        {
                            let _ =
                                MsgWaitForMultipleObjects(None, false, PUMP_WAKE_MS, QS_ALLINPUT);
                        }
                    }
                }
                close_edge();
            })?;
        let thread_id = ready_rx
            .recv()
            .map_err(|_| std::io::Error::other("companion drag edge thread exited early"))?;
        Ok(Self {
            thread_id,
            edge,
            stopping,
            pending,
            join: Some(join),
        })
    }

    pub(crate) fn arm(&self, cursor: Point, delta: Point) {
        *self.edge.lock().unwrap_or_else(|e| e.into_inner()) = Some((cursor, delta));
        self.wake_update();
    }

    pub(crate) fn clear(&self) {
        *self.edge.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.wake_update();
    }

    fn wake_update(&self) {
        if mark_update(&self.pending) {
            unsafe {
                let _ = PostThreadMessageW(
                    self.thread_id,
                    WM_COMPANION_EDGE_UPDATE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }
}

impl Drop for EdgeTargetThread {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        *self.edge.lock().unwrap_or_else(|e| e.into_inner()) = None;
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(join) = self.join.take() {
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
    fn edge_target_drop_cancels_live_token() {
        let token = CancellationToken::new();
        let live = Rc::new(RefCell::new(Some(token.clone())));
        let target = EdgeTarget {
            events: Arc::new(CaptureQueue::default()),
            delta: Point::default(),
            live: live.clone(),
        };
        assert!(!token.is_cancelled());
        drop(target);
        assert!(token.is_cancelled());
        assert!(live.borrow().is_none());
    }
}

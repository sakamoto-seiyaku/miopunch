//! Windows owns both sides of an Explorer gesture. Only an OLE file offer at an
//! arranged edge can hand off a held button. The receiver chooses its own path.
use std::{cell::RefCell, ffi::OsString, os::windows::ffi::OsStringExt, path::PathBuf};

use tokio_util::sync::CancellationToken;
use windows::{
    Win32::{
        Foundation::{HWND, POINTL},
        System::{
            Com::{DVASPECT_CONTENT, FORMATETC, IDataObject, TYMED_HGLOBAL},
            Ole::{
                CF_HDROP, DROPEFFECT, DROPEFFECT_NONE, IDropTarget, IDropTarget_Impl,
                OleInitialize, OleUninitialize, RegisterDragDrop, ReleaseStgMedium, RevokeDragDrop,
            },
            SystemServices::MODIFIERKEYS_FLAGS,
        },
        UI::{
            Shell::{DragQueryFileW, HDROP},
            WindowsAndMessaging::{
                CreateWindowExW, DestroyWindow, LWA_ALPHA, SW_SHOWNOACTIVATE,
                SetLayeredWindowAttributes, ShowWindow, WS_EX_LAYERED, WS_EX_NOACTIVATE,
                WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
            },
        },
    },
    core::{Ref, Result, implement, w},
};

use crate::{desktop_input::Point, native_desktop_input::Capture};

mod explorer;
mod incoming;
pub(crate) use incoming::{Incoming, SaveDrop};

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

struct EdgeWindow {
    window: HWND,
    point: Point,
    _apartment: Apartment,
}
impl EdgeWindow {
    fn open(
        point: Point,
        delta: Point,
        events: tokio::sync::mpsc::Sender<Capture>,
    ) -> Result<Self> {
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
        let target: IDropTarget = EdgeTarget {
            events,
            delta,
            live: RefCell::new(None),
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
            _apartment: apartment,
        })
    }
}
impl Drop for EdgeWindow {
    fn drop(&mut self) {
        unsafe {
            let _ = RevokeDragDrop(self.window);
            let _ = DestroyWindow(self.window);
        }
    }
}

thread_local! {
    static EDGE: RefCell<Option<EdgeWindow>> = const { RefCell::new(None) };
}
pub(crate) fn update_edge(
    edge: Option<(Point, Point)>,
    events: tokio::sync::mpsc::Sender<Capture>,
) {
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

fn dragged_files(data: &IDataObject) -> Option<Vec<PathBuf>> {
    let format = FORMATETC {
        cfFormat: CF_HDROP.0,
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
        ..Default::default()
    };
    // The medium belongs to this GetData call; the shell continues to own the
    // drag. Read only its names, then release it exactly once.
    unsafe {
        let mut medium = data.GetData(&format).ok()?;
        let drop = HDROP(medium.u.hGlobal.0);
        let count = DragQueryFileW(drop, u32::MAX, None);
        let paths = (0..count)
            .map(|index| {
                let len = DragQueryFileW(drop, index, None) as usize;
                let mut name = vec![0; len + 1];
                (len > 0 && DragQueryFileW(drop, index, Some(&mut name)) as usize == len)
                    .then(|| PathBuf::from(OsString::from_wide(&name[..len])))
                    .filter(|p| p.is_absolute())
            })
            .collect::<Option<Vec<_>>>();
        ReleaseStgMedium(&mut medium);
        paths.filter(|p| !p.is_empty())
    }
}

#[implement(IDropTarget)]
struct EdgeTarget {
    events: tokio::sync::mpsc::Sender<Capture>,
    delta: Point,
    live: RefCell<Option<CancellationToken>>,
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
            if self
                .events
                .try_send(Capture::FileDrag {
                    cursor: Point::new(at.x, at.y),
                    delta: self.delta,
                    paths,
                    live: live.clone(),
                })
                .is_ok()
            {
                self.live.replace(Some(live));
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
        if let Some(token) = self.live.take() {
            token.cancel();
        }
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

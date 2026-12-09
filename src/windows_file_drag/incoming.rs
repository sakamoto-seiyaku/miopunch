mod data;
mod stream;

use super::{Apartment, explorer};
use crate::{
    desktop_input::Point,
    native_client::ClientError,
    native_desktop_input::{DropCallbacks, FocusStop, IncomingDrag, SaveDrop},
    native_file_transfer::DragSelection,
    windows_desktop_input::PhysicalPixels,
};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use windows::{
    Win32::{
        Foundation::{
            DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, E_FAIL, HWND, LPARAM,
            POINT, S_OK, WPARAM,
        },
        System::{
            Ole::{
                DROPEFFECT, DROPEFFECT_COPY, DoDragDrop, IDropSource, IDropSource_Impl,
                IDropSourceNotify, IDropSourceNotify_Impl,
            },
            SystemServices::MODIFIERKEYS_FLAGS,
            Threading::GetCurrentThreadId,
        },
        UI::WindowsAndMessaging::{
            DispatchMessageW, GA_ROOT, GetAncestor, GetClassNameW, GetPhysicalCursorPos, IDC_NO,
            IsChild, LoadCursorW, MSG, MsgWaitForMultipleObjects, PM_NOREMOVE, PM_REMOVE,
            PeekMessageW, PostThreadMessageW, QS_ALLINPUT, SetCursor, TranslateMessage,
            WM_MOUSEMOVE, WM_QUIT, WindowFromPoint,
        },
    },
    core::{BOOL, HRESULT, Result, implement},
};

struct Release {
    at: Option<Point>,
    resolved: bool,
    ended: bool,
    discard: Option<Box<dyn FnOnce() + Send>>,
}

impl Release {
    fn end(&mut self, accepted: bool) -> Option<Box<dyn FnOnce() + Send>> {
        self.ended = true;
        if accepted {
            self.discard.take();
        } else if self.at.is_some() {
            return self.discard.take();
        }
        None
    }
}

pub(crate) struct Incoming {
    cancel: CancellationToken,
    release: Arc<Mutex<Release>>,
    thread_id: u32,
    activation: Option<oneshot::Sender<()>>,
}

impl Incoming {
    pub(crate) async fn prepare(
        selection: DragSelection,
        focus: CancellationToken,
        DropCallbacks {
            save,
            claim,
            discard,
        }: DropCallbacks,
        timeout: Duration,
    ) -> std::result::Result<Self, ClientError> {
        let cancel = CancellationToken::new();
        let release = Arc::new(Mutex::new(Release {
            at: None,
            resolved: false,
            ended: false,
            discard: Some(discard),
        }));
        let save = Arc::new(Mutex::new(Some(save)));
        let (ready, start) = oneshot::channel();
        let (activation, activate) = oneshot::channel();
        let extraction = Arc::new(data::Extraction::for_release(claim));
        let thread_save = save.clone();
        let source_cancel = cancel.clone();
        let source_release = release.clone();
        let executor = tokio::runtime::Handle::current();
        thread::Builder::new()
            .name("miocube-file-drop".into())
            .spawn(move || {
                let thread_id = unsafe { GetCurrentThreadId() };
                let stopping = Arc::new(AtomicBool::new(false));
                let lifetime = Arc::new(ApartmentLifetime {
                    thread_id,
                    stopping: stopping.clone(),
                });
                let setup = (|| -> Result<_> {
                    let pixels = PhysicalPixels::enter()
                        .map_err(|error| windows::core::Error::new(E_FAIL, error.to_string()))?;
                    let apartment = Apartment::open()?;
                    let data = data::create(
                        &selection,
                        extraction.clone(),
                        thread_save.clone(),
                        lifetime.clone(),
                        executor,
                    )?;
                    Ok((pixels, apartment, data))
                })();
                let (_pixels, _apartment, (data, attachment)) = match setup {
                    Ok(state) => state,
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        return;
                    }
                };
                let mut message = MSG::default();
                unsafe {
                    let _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE);
                }
                let explorer_accepted = Rc::new(Cell::new(false));
                let source: IDropSource = Source {
                    cancel: source_cancel.clone(),
                    release: source_release.clone(),
                    save: thread_save.clone(),
                    application_supported: attachment.is_some(),
                    explorer_accepted: explorer_accepted.clone(),
                    explorer_hover: RefCell::new(None),
                    target: Cell::new(HWND::default()),
                    feedback: Cell::new(None),
                    refresh_requested: Cell::new(false),
                    extraction: extraction.clone(),
                }
                .into();
                if ready.send(Ok(thread_id)).is_err()
                    || activate.blocking_recv().is_err()
                    || source_cancel.is_cancelled()
                {
                    return;
                }
                let mut effect = DROPEFFECT::default();
                let result = unsafe { DoDragDrop(&data, &source, DROPEFFECT_COPY, &mut effect) };
                let application_accepted =
                    result == DRAGDROP_S_DROP && effect.contains(DROPEFFECT_COPY);
                extraction.finish_drop(application_accepted);
                if application_accepted {
                    if let Some(attachment) = &attachment {
                        let _ = attachment.stage();
                    }
                }
                let discard = source_release
                    .lock()
                    .unwrap()
                    .end(application_accepted || explorer_accepted.get());
                if let Some(discard) = discard {
                    discard();
                }
                source_cancel.cancel();
                drop(attachment);
                drop(thread_save);
                drop(source);
                drop(data);
                drop(lifetime);
                // Cross-process COM proxies can outlive DoDragDrop. Keep
                // dispatching until the last data object or stream releases us.
                unsafe {
                    while !stopping.load(Ordering::Acquire) {
                        while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                            if message.message == WM_QUIT {
                                stopping.store(true, Ordering::Release);
                                break;
                            }
                            if stopping.load(Ordering::Acquire) {
                                break;
                            }
                            let _ = TranslateMessage(&message);
                            DispatchMessageW(&message);
                        }
                        if !stopping.load(Ordering::Acquire) {
                            let _ = MsgWaitForMultipleObjects(
                                None,
                                false,
                                super::PUMP_WAKE_MS,
                                QS_ALLINPUT,
                            );
                        }
                    }
                }
            })
            .map_err(|error| windows::core::Error::new(E_FAIL, error.to_string()))?;
        let thread_id = tokio::select! {
            _ = focus.cancelled() => return Err("drop preparation cancelled".into()),
            result = tokio::time::timeout(timeout, start) => result???,
        };
        let wake = cancel.clone();
        let pending_release = release.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = wake.cancelled() => {},
                _ = focus.cancelled() => {
                    // Once the button-up was handed to OLE, resolve that
                    // latched drop even if focus leaves the desktop.
                    if pending_release.lock().unwrap().at.is_some() { return; }
                    wake.cancel();
                }
            }
            wake_drag(thread_id);
        });
        Ok(Self {
            cancel,
            release,
            thread_id,
            activation: Some(activation),
        })
    }

    fn cancel(&self) {
        self.cancel.cancel();
        wake_drag(self.thread_id);
    }
}

impl IncomingDrag for Incoming {
    fn activate(&mut self) -> std::result::Result<(), ClientError> {
        self.activation
            .take()
            .ok_or("drop already active")?
            .send(())
            .map_err(|_| "drop preparation ended".into())
    }

    fn release(&self, point: Point, focus: &FocusStop) {
        let discard = focus.while_active(|| {
            let mut release = self.release.lock().unwrap();
            release.at = Some(point);
            if release.ended {
                release.discard.take()
            } else {
                wake_drag(self.thread_id);
                None
            }
        });
        if let Some(Some(discard)) = discard {
            discard();
        }
    }

    fn release_pending(&self) -> bool {
        let release = self.release.lock().unwrap();
        release.at.is_some() && !release.resolved && !release.ended
    }
}

impl Drop for Incoming {
    fn drop(&mut self) {
        if self.release.lock().unwrap().at.is_none() {
            self.cancel();
        }
    }
}

fn wake_drag(thread_id: u32) {
    unsafe {
        let _ = PostThreadMessageW(thread_id, WM_MOUSEMOVE, WPARAM(0), LPARAM(0));
    }
}

struct ApartmentLifetime {
    thread_id: u32,
    stopping: Arc<AtomicBool>,
}

impl Drop for ApartmentLifetime {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
}

fn hit_window(point: Point) -> HWND {
    unsafe {
        WindowFromPoint(POINT {
            x: point.x,
            y: point.y,
        })
    }
}

fn explorer_window(hit: HWND) -> bool {
    let mut name = [0u16; 64];
    let len = unsafe { GetClassNameW(GetAncestor(hit, GA_ROOT), &mut name) };
    len > 0
        && matches!(
            String::from_utf16_lossy(&name[..len as usize]).as_str(),
            "CabinetWClass" | "ExploreWClass" | "Progman" | "WorkerW"
        )
}

fn physical_cursor() -> Option<Point> {
    let mut point = POINT::default();
    unsafe { GetPhysicalCursorPos(&mut point).ok()? };
    Some(Point::new(point.x, point.y))
}

#[implement(IDropSource, IDropSourceNotify, Agile = false)]
struct Source {
    cancel: CancellationToken,
    release: Arc<Mutex<Release>>,
    save: Arc<Mutex<Option<SaveDrop>>>,
    application_supported: bool,
    explorer_accepted: Rc<Cell<bool>>,
    explorer_hover: RefCell<Option<(Point, Option<PathBuf>)>>,
    target: Cell<HWND>,
    feedback: Cell<Option<(Point, DROPEFFECT)>>,
    refresh_requested: Cell<bool>,
    extraction: Arc<data::Extraction>,
}

impl IDropSource_Impl for Source_Impl {
    fn QueryContinueDrag(&self, escape: BOOL, _: MODIFIERKEYS_FLAGS) -> HRESULT {
        if escape.as_bool() || self.cancel.is_cancelled() {
            self.cancel.cancel();
            return DRAGDROP_S_CANCEL;
        }
        let Some(point) = self.release.lock().unwrap().at else {
            return S_OK;
        };
        let result = self.resolve_drop(point);
        if result != S_OK {
            // OLE has chosen its target. Allow pointer movement again even
            // if the application reads the attachment before returning.
            self.release.lock().unwrap().resolved = true;
        }
        result
    }

    fn GiveFeedback(&self, effect: DROPEFFECT) -> HRESULT {
        let at = physical_cursor();
        self.feedback.set(at.map(|point| (point, effect)));
        let allowed = at.is_some_and(|point| {
            let hit = hit_window(point);
            if hit.is_invalid() {
                false
            } else if explorer_window(hit) {
                let cached = self
                    .explorer_hover
                    .borrow()
                    .as_ref()
                    .filter(|(previous, _)| *previous == point)
                    .map(|(_, folder)| folder.is_some());
                cached.unwrap_or_else(|| {
                    let folder = explorer::folder_at(point).ok().flatten();
                    let allowed = folder.is_some();
                    *self.explorer_hover.borrow_mut() = Some((point, folder));
                    allowed
                })
            } else {
                self.application_supported && effect.contains(DROPEFFECT_COPY)
            }
        });
        if !allowed && let Ok(cursor) = unsafe { LoadCursorW(None, IDC_NO) } {
            unsafe {
                SetCursor(Some(cursor));
            }
            return S_OK;
        }
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

impl Source_Impl {
    fn resolve_drop(&self, point: Point) -> HRESULT {
        let hit = hit_window(point);
        if !hit.is_invalid() && explorer_window(hit) {
            // Resolve the latched release position on the OLE apartment, not
            // the member input task. Files owns the copy from this point on.
            if let Ok(Some(directory)) = explorer::folder_at(point)
                && !self.cancel.is_cancelled()
                && let Some(save) = self.save.lock().unwrap().take()
            {
                self.explorer_accepted.set(save(directory).is_ok());
            }
            // Prevent the Shell from copying a second time.
            return DRAGDROP_S_CANCEL;
        }
        if !self.application_supported || physical_cursor() != Some(point) {
            return DRAGDROP_S_CANCEL;
        }
        let target = self.target.get();
        let target_owns_hit =
            !target.is_invalid() && (target == hit || unsafe { IsChild(target, hit).as_bool() });
        if !hit.is_invalid() {
            if target_owns_hit
                && let Some((at, effect)) = self.feedback.get()
                && at == point
            {
                if effect.contains(DROPEFFECT_COPY) {
                    self.extraction.begin_drop();
                    return DRAGDROP_S_DROP;
                }
                return DRAGDROP_S_CANCEL;
            }
            // The final mouse move may still be in OLE's queue. Give it one
            // pass to update DragOver at the release point.
            if !self.refresh_requested.replace(true) {
                wake_drag(unsafe { GetCurrentThreadId() });
                return S_OK;
            }
        }
        DRAGDROP_S_CANCEL
    }
}

impl IDropSourceNotify_Impl for Source_Impl {
    fn DragEnterTarget(&self, target: HWND) -> Result<()> {
        self.target.set(target);
        self.feedback.set(None);
        self.explorer_hover.borrow_mut().take();
        Ok(())
    }

    fn DragLeaveTarget(&self) -> Result<()> {
        self.target.set(HWND::default());
        self.feedback.set(None);
        self.explorer_hover.borrow_mut().take();
        Ok(())
    }
}

mod data;
mod stream;

use super::{Apartment, explorer};
use crate::{
    desktop_input::Point, native_client::ClientError, native_file_transfer::DragSelection,
    windows_desktop_input::PhysicalPixels,
};
use std::{
    cell::Cell,
    path::PathBuf,
    sync::{Arc, Mutex},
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
            DispatchMessageW, GA_ROOT, GetAncestor, GetClassNameW, GetMessageW,
            GetPhysicalCursorPos, IsChild, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW,
            TranslateMessage, WM_MOUSEMOVE, WM_QUIT, WindowFromPoint,
        },
    },
    core::{BOOL, HRESULT, Result, implement},
};

pub(crate) type SaveDrop = Box<
    dyn FnOnce(
            PathBuf,
        ) -> std::result::Result<
            tokio::sync::oneshot::Receiver<std::result::Result<(), String>>,
            ClientError,
        > + Send,
>;

pub(crate) struct Incoming {
    cancel: CancellationToken,
    release: Arc<Mutex<Option<Point>>>,
    save: Arc<Mutex<Option<SaveDrop>>>,
    application_file: bool,
    thread_id: u32,
    activation: Option<oneshot::Sender<()>>,
}

impl Incoming {
    pub(crate) async fn prepare(
        selection: DragSelection,
        focus: CancellationToken,
        save: SaveDrop,
        claim: Box<dyn FnOnce() -> tokio_util::sync::DropGuard + Send>,
        timeout: Duration,
    ) -> std::result::Result<Self, ClientError> {
        let cancel = focus.child_token();
        let release = Arc::new(Mutex::new(None));
        let save = Arc::new(Mutex::new(Some(save)));
        let application_file =
            matches!(selection.items.as_slice(), [file] if file.tree_entries.is_none());
        let (ready, start) = oneshot::channel();
        let (activation, activate) = oneshot::channel();
        let extraction = Arc::new(data::Extraction::for_release(claim));
        let thread_save = save.clone();
        let source_cancel = cancel.clone();
        let source_release = release.clone();
        thread::Builder::new()
            .name("miocube-file-drop".into())
            .spawn(move || {
                let thread_id = unsafe { GetCurrentThreadId() };
                let lifetime = Arc::new(ApartmentLifetime(thread_id));
                let setup = (|| -> Result<_> {
                    let pixels = PhysicalPixels::enter()
                        .map_err(|error| windows::core::Error::new(E_FAIL, error.to_string()))?;
                    let apartment = Apartment::open()?;
                    let data = data::create(
                        &selection,
                        extraction.clone(),
                        thread_save,
                        lifetime.clone(),
                    )?;
                    Ok((pixels, apartment, data))
                })();
                let (_pixels, _apartment, data) = match setup {
                    Ok(state) => state,
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        return;
                    }
                };
                let mut message = MSG::default();
                unsafe {
                    PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE);
                }
                let source: IDropSource = Source {
                    cancel: source_cancel.clone(),
                    release: source_release,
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
                extraction
                    .finish_drop(result == DRAGDROP_S_DROP && effect.contains(DROPEFFECT_COPY));
                source_cancel.cancel();
                eprintln!("desktop OLE drop returned {result:?}, effect {}", effect.0);
                drop(source);
                drop(data);
                drop(lifetime);
                // Cross-process COM proxies can outlive DoDragDrop. Keep
                // dispatching until the last data object or stream releases us.
                unsafe {
                    while GetMessageW(&mut message, None, 0, 0).0 > 0 {
                        let _ = TranslateMessage(&message);
                        DispatchMessageW(&message);
                    }
                }
            })
            .map_err(|error| windows::core::Error::new(E_FAIL, error.to_string()))?;
        let thread_id = tokio::select! {
            _ = cancel.cancelled() => return Err("drop preparation cancelled".into()),
            result = tokio::time::timeout(timeout, start) => result???,
        };
        Ok(Self {
            cancel,
            release,
            save,
            application_file,
            thread_id,
            activation: Some(activation),
        })
    }

    pub(crate) fn activate(&mut self) -> std::result::Result<(), ClientError> {
        self.activation
            .take()
            .ok_or("drop already active")?
            .send(())
            .map_err(|_| "drop preparation ended".into())
    }

    pub(crate) fn release(&self, point: Point) -> std::result::Result<(), ClientError> {
        if self.cancel.is_cancelled() {
            return Ok(());
        }
        let _pixels = PhysicalPixels::enter()?;
        let hit = hit_window(point);
        if hit.is_invalid() {
            self.cancel();
        } else if explorer_window(hit) {
            let _apartment = Apartment::open()?;
            let directory = explorer::folder_at(point)?;
            if !self.cancel.is_cancelled()
                && let Some(directory) = directory
                && let Some(save) = self.save.lock().unwrap().take()
            {
                // Files writes the Explorer directory directly. Cancel the
                // Shell hover so it cannot write a second copy.
                self.cancel();
                save(directory)?;
            } else {
                self.cancel();
            }
        } else if self.application_file {
            *self.release.lock().unwrap() = Some(point);
            wake_drag(self.thread_id);
        } else {
            self.cancel();
        }
        Ok(())
    }

    fn cancel(&self) {
        self.cancel.cancel();
        wake_drag(self.thread_id);
    }
}

impl Drop for Incoming {
    fn drop(&mut self) {
        if self.release.lock().unwrap().is_none() {
            self.cancel();
        }
    }
}

fn wake_drag(thread_id: u32) {
    unsafe {
        let _ = PostThreadMessageW(thread_id, WM_MOUSEMOVE, WPARAM(0), LPARAM(0));
    }
}

struct ApartmentLifetime(u32);

impl Drop for ApartmentLifetime {
    fn drop(&mut self) {
        unsafe {
            let _ = PostThreadMessageW(self.0, WM_QUIT, WPARAM(0), LPARAM(0));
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
    release: Arc<Mutex<Option<Point>>>,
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
        let Some(point) = *self.release.lock().unwrap() else {
            return S_OK;
        };
        if physical_cursor() != Some(point) {
            return DRAGDROP_S_CANCEL;
        }
        let hit = hit_window(point);
        let target = self.target.get();
        let target_owns_hit =
            !target.is_invalid() && (target == hit || unsafe { IsChild(target, hit).as_bool() });
        if !hit.is_invalid() && !explorer_window(hit) {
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

    fn GiveFeedback(&self, effect: DROPEFFECT) -> HRESULT {
        self.feedback
            .set(physical_cursor().map(|point| (point, effect)));
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

impl IDropSourceNotify_Impl for Source_Impl {
    fn DragEnterTarget(&self, target: HWND) -> Result<()> {
        self.target.set(target);
        self.feedback.set(None);
        Ok(())
    }

    fn DragLeaveTarget(&self) -> Result<()> {
        self.target.set(HWND::default());
        self.feedback.set(None);
        Ok(())
    }
}

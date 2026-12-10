mod data;
mod stream;

use super::{Apartment, explorer};
use crate::{
    desktop_input::Point,
    native_client::ClientError,
    native_desktop_input::{DropCallbacks, FocusStop, IncomingDrag, SaveDrop},
    native_file_transfer::DragSelection,
    windows_desktop_input::{PhysicalPixels, default_input_desktop},
};
use std::{
    cell::Cell,
    collections::HashMap,
    rc::Rc,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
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
    fn end(&mut self, accepted: bool, staging: bool) -> Option<Box<dyn FnOnce() + Send>> {
        self.ended = true;
        if staging {
            // Staging (including late asynchronous reads) owns discard.
            return None;
        }
        if accepted {
            self.discard.take();
        } else if self.at.is_some() {
            return self.discard.take();
        }
        // A release can arrive after OLE has cancelled hover. Keep discard
        // until that actual button-up hands us a released selection.
        None
    }
}

pub(crate) struct Incoming {
    cancel: CancellationToken,
    release: Arc<Mutex<Release>>,
    apartment: Arc<ApartmentState>,
    activation: Option<oneshot::Sender<mpsc::SyncSender<Result<()>>>>,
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
        let (activation, activate) = oneshot::channel::<mpsc::SyncSender<Result<()>>>();
        let extraction = Arc::new(data::Extraction::for_release(claim, release.clone()));
        let sta_extraction = extraction.clone();
        let thread_save = save.clone();
        let source_cancel = cancel.clone();
        let source_gesture = focus.clone();
        let source_release = release.clone();
        let executor = tokio::runtime::Handle::current();
        thread::Builder::new()
            .name("miocube-file-drop".into())
            .spawn(move || {
                let thread_id = unsafe { GetCurrentThreadId() };
                let stopping = Arc::new(AtomicBool::new(false));
                let (apartment_state, _exit_guard) = register_apartment(thread_id, &stopping);
                let lifetime = Arc::new(ApartmentLifetime {
                    thread_id,
                    stopping: stopping.clone(),
                });
                let setup = (|| -> Result<_> {
                    require_default_desktop(thread_id)?;
                    let pixels = PhysicalPixels::enter()
                        .map_err(|error| windows::core::Error::new(E_FAIL, error.to_string()))?;
                    let apartment = Apartment::open()?;
                    let data = data::create(
                        &selection,
                        sta_extraction.clone(),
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
                    gesture: source_gesture.clone(),
                    release: source_release.clone(),
                    save: thread_save.clone(),
                    application_supported: attachment.is_some(),
                    explorer_accepted: explorer_accepted.clone(),
                    explorer_hover: Cell::new(None),
                    probing_hover: Cell::new(false),
                    resolving: Cell::new(false),
                    target: Cell::new(HWND::default()),
                    feedback: Cell::new(None),
                    refresh_requested: Cell::new(false),
                    extraction: sta_extraction.clone(),
                }
                .into();
                if ready.send(Ok(apartment_state.clone())).is_err() {
                    return;
                }
                let Ok(activated) = activate.blocking_recv() else {
                    return;
                };
                let result = require_default_desktop(thread_id).and_then(|()| {
                    if source_cancel.is_cancelled() || source_gesture.is_cancelled() {
                        return Err(windows::core::Error::new(
                            E_FAIL,
                            "drop activation cancelled",
                        ));
                    }
                    Ok(())
                });
                let active = result.is_ok();
                if activated.send(result).is_err() || !active {
                    return;
                }
                let mut effect = DROPEFFECT::default();
                let result = unsafe { DoDragDrop(&data, &source, DROPEFFECT_COPY, &mut effect) };
                let application_accepted =
                    result == DRAGDROP_S_DROP && effect.contains(DROPEFFECT_COPY);
                sta_extraction.finish_drop(application_accepted);
                if application_accepted {
                    if let Some(attachment) = &attachment {
                        let _ = attachment.stage();
                    }
                }
                let accepted = application_accepted || explorer_accepted.get();
                let discard = source_release
                    .lock()
                    .unwrap()
                    .end(accepted, application_accepted);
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
                // dispatching until the last data object or stream releases us,
                // bounded by idle and stalled-progress cutoffs so a leaked
                // proxy cannot strand this STA thread indefinitely without
                // cutting off active staging or large streaming drops.
                let post_drop_started = Instant::now();
                let mut last_message = post_drop_started;
                let timed_out = |last_message: Instant| {
                    let now = Instant::now();
                    let last_progress = apartment_state.last_progress_at().max(post_drop_started);
                    let since_progress = now.saturating_duration_since(last_progress);
                    let idle = now.saturating_duration_since(last_message.max(last_progress));
                    post_drop_timed_out(
                        since_progress,
                        idle,
                        accepted,
                        apartment_state.has_active_io(),
                    )
                };
                unsafe {
                    while !stopping.load(Ordering::Acquire) && !timed_out(last_message) {
                        let mut dispatched = false;
                        for _ in 0..32 {
                            if !PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                                break;
                            }
                            dispatched = true;
                            if message.message == WM_QUIT {
                                stopping.swap(true, Ordering::AcqRel);
                                break;
                            }
                            if stopping.load(Ordering::Acquire) {
                                break;
                            }
                            let _ = TranslateMessage(&message);
                            DispatchMessageW(&message);
                        }
                        if dispatched {
                            last_message = Instant::now();
                        }
                        if !stopping.load(Ordering::Acquire) && !timed_out(last_message) {
                            let _ = MsgWaitForMultipleObjects(
                                None,
                                false,
                                super::PUMP_WAKE_MS,
                                QS_ALLINPUT,
                            );
                        }
                    }
                }
                stopping.swap(true, Ordering::AcqRel);
            })
            .map_err(|error| windows::core::Error::new(E_FAIL, error.to_string()))?;
        let apartment = tokio::select! {
            _ = focus.cancelled() => return Err("drop preparation cancelled".into()),
            result = tokio::time::timeout(timeout, start) => result???,
        };
        let wake = cancel.clone();
        let pending_release = release.clone();
        let wake_apartment = apartment.clone();
        tokio::spawn(async move {
            let mut desktop = tokio::time::interval(Duration::from_millis(100));
            loop {
                tokio::select! {
                    _ = wake.cancelled() => break,
                    _ = focus.cancelled() => {
                        if !pending_release.lock().unwrap().ended {
                            wake.cancel();
                            extraction.cancel_staging();
                        }
                        break;
                    }
                    _ = desktop.tick() => {
                        let uncommitted = {
                            let release = pending_release.lock().unwrap();
                            !release.resolved && !release.ended
                        };
                        if uncommitted && !default_input_desktop(wake_apartment.thread_id) {
                            wake.cancel();
                            break;
                        }
                    }
                }
            }
            wake_apartment.post_message_if_alive(WM_MOUSEMOVE);
        });
        Ok(Self {
            cancel,
            release,
            apartment,
            activation: Some(activation),
        })
    }

    fn cancel(&self) {
        self.cancel.cancel();
        self.apartment.post_message_if_alive(WM_MOUSEMOVE);
    }
}

impl IncomingDrag for Incoming {
    fn activate(&mut self) -> std::result::Result<(), ClientError> {
        let (activated, result) = mpsc::sync_channel(1);
        self.activation
            .take()
            .ok_or("drop already active")?
            .send(activated)
            .map_err(|_| "drop preparation ended")?;
        result.recv_timeout(Duration::from_secs(1))??;
        Ok(())
    }

    fn release(&self, point: Point, focus: &FocusStop) {
        let discard = focus.while_active(|| {
            let mut release = self.release.lock().unwrap();
            release.at = Some(point);
            if release.ended {
                release.discard.take()
            } else {
                self.apartment.post_message_if_alive(WM_MOUSEMOVE);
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

const STAGE_INACTIVITY_TIMEOUT: Duration = Duration::from_secs(120);
const POST_DROP_IDLE_TIMEOUT: Duration = STAGE_INACTIVITY_TIMEOUT;
const POST_CANCEL_IDLE_TIMEOUT: Duration = Duration::from_secs(5);
const POST_DROP_STALLED_TIMEOUT: Duration = Duration::from_secs(5 * 60);

pub(super) fn post_drop_timed_out(
    since_progress: Duration,
    idle: Duration,
    accepted: bool,
    active_io: bool,
) -> bool {
    if accepted && active_io {
        return false;
    }
    let idle_limit = if accepted {
        POST_DROP_IDLE_TIMEOUT
    } else {
        POST_CANCEL_IDLE_TIMEOUT
    };
    since_progress >= POST_DROP_STALLED_TIMEOUT || idle >= idle_limit
}

fn wake_drag(thread_id: u32) {
    unsafe {
        let _ = PostThreadMessageW(thread_id, WM_MOUSEMOVE, WPARAM(0), LPARAM(0));
    }
}

pub(super) struct ApartmentState {
    thread_id: u32,
    created_at: Instant,
    last_progress_us: AtomicU64,
    active_io: AtomicUsize,
    shutdown: Mutex<bool>,
}

impl ApartmentState {
    fn new(thread_id: u32) -> Self {
        Self {
            thread_id,
            created_at: Instant::now(),
            last_progress_us: AtomicU64::new(0),
            active_io: AtomicUsize::new(0),
            shutdown: Mutex::new(false),
        }
    }

    fn note_activity(&self) {
        let elapsed_us = self
            .created_at
            .elapsed()
            .as_micros()
            .min(u128::from(u64::MAX)) as u64;
        self.last_progress_us
            .fetch_max(elapsed_us, Ordering::Release);
    }

    pub(super) fn last_progress_at(&self) -> Instant {
        self.created_at + Duration::from_micros(self.last_progress_us.load(Ordering::Acquire))
    }

    pub(super) fn has_active_io(&self) -> bool {
        self.active_io.load(Ordering::Acquire) > 0
    }

    fn post_message_if_alive(&self, message: u32) -> bool {
        if self.thread_id == 0 {
            return false;
        }
        let exited = self.shutdown.lock().unwrap_or_else(|e| e.into_inner());
        if *exited {
            return false;
        }
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, message, WPARAM(0), LPARAM(0));
        }
        true
    }
}

fn apartment_states() -> &'static Mutex<HashMap<usize, Arc<ApartmentState>>> {
    static STATES: OnceLock<Mutex<HashMap<usize, Arc<ApartmentState>>>> = OnceLock::new();
    STATES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn apartment_key(stopping: &Arc<AtomicBool>) -> usize {
    Arc::as_ptr(stopping) as usize
}

pub(super) struct StaExitGuard {
    key: usize,
    stopping: Arc<AtomicBool>,
    state: Arc<ApartmentState>,
}

impl Drop for StaExitGuard {
    fn drop(&mut self) {
        self.stopping.swap(true, Ordering::AcqRel);
        {
            let mut exited = self.state.shutdown.lock().unwrap_or_else(|e| e.into_inner());
            *exited = true;
        }
        apartment_states()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.key);
    }
}

pub(super) fn register_apartment(
    thread_id: u32,
    stopping: &Arc<AtomicBool>,
) -> (Arc<ApartmentState>, StaExitGuard) {
    let state = Arc::new(ApartmentState::new(thread_id));
    let key = apartment_key(stopping);
    apartment_states()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key, state.clone());
    let guard = StaExitGuard {
        key,
        stopping: stopping.clone(),
        state: state.clone(),
    };
    (state, guard)
}

pub(super) struct StreamIoGuard {
    state: Option<Arc<ApartmentState>>,
}

impl Drop for StreamIoGuard {
    fn drop(&mut self) {
        if let Some(state) = &self.state {
            state.note_activity();
            state.active_io.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

struct ApartmentLifetime {
    thread_id: u32,
    stopping: Arc<AtomicBool>,
}

impl ApartmentLifetime {
    fn state(&self) -> Option<Arc<ApartmentState>> {
        if self.thread_id == 0 {
            return None;
        }
        apartment_states()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&apartment_key(&self.stopping))
            .cloned()
    }

    pub(super) fn note_activity(&self) {
        if let Some(state) = self.state() {
            state.note_activity();
        }
    }

    pub(super) fn begin_io(&self) -> StreamIoGuard {
        let state = self.state();
        if let Some(state) = &state {
            state.note_activity();
            state.active_io.fetch_add(1, Ordering::AcqRel);
        }
        StreamIoGuard { state }
    }
}

impl Drop for ApartmentLifetime {
    fn drop(&mut self) {
        let already_stopped = self.stopping.swap(true, Ordering::AcqRel);
        if already_stopped || self.thread_id == 0 {
            return;
        }
        if unsafe { GetCurrentThreadId() } == self.thread_id {
            return;
        }
        if let Some(state) = self.state() {
            state.post_message_if_alive(WM_QUIT);
        }
    }
}

fn require_default_desktop(thread_id: u32) -> Result<()> {
    if default_input_desktop(thread_id) {
        Ok(())
    } else {
        Err(windows::core::Error::new(
            E_FAIL,
            "the Default input desktop is not active",
        ))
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

const EXPLORER_HOVER_INTERVAL: Duration = Duration::from_millis(120);

#[derive(Clone, Copy)]
struct ExplorerHover {
    at: Instant,
    point: Point,
    hit: HWND,
    allowed: bool,
}

#[implement(IDropSource, IDropSourceNotify, Agile = false)]
struct Source {
    cancel: CancellationToken,
    gesture: CancellationToken,
    release: Arc<Mutex<Release>>,
    save: Arc<Mutex<Option<SaveDrop>>>,
    application_supported: bool,
    explorer_accepted: Rc<Cell<bool>>,
    explorer_hover: Cell<Option<ExplorerHover>>,
    probing_hover: Cell<bool>,
    resolving: Cell<bool>,
    target: Cell<HWND>,
    feedback: Cell<Option<(Point, DROPEFFECT)>>,
    refresh_requested: Cell<bool>,
    extraction: Arc<data::Extraction>,
}

impl IDropSource_Impl for Source_Impl {
    fn QueryContinueDrag(&self, escape: BOOL, _: MODIFIERKEYS_FLAGS) -> HRESULT {
        if escape.as_bool() || self.cancel.is_cancelled() || self.gesture.is_cancelled() {
            self.cancel.cancel();
            return DRAGDROP_S_CANCEL;
        }
        let Some(point) = self.release.lock().unwrap().at else {
            return S_OK;
        };
        if self.probing_hover.get() || self.resolving.replace(true) {
            return S_OK;
        }
        let result = self.resolve_drop(point);
        self.resolving.set(false);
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
                self.explorer_feedback(point, hit)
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
    fn explorer_feedback(&self, point: Point, hit: HWND) -> bool {
        if let Some(previous) = self.explorer_hover.get() {
            if previous.at.elapsed() < EXPLORER_HOVER_INTERVAL {
                return previous.hit == hit
                    && previous.point.x.abs_diff(point.x) <= 8
                    && previous.point.y.abs_diff(point.y) <= 8
                    && previous.allowed;
            }
        }
        if self.resolving.get() || self.probing_hover.replace(true) {
            return false;
        }
        let allowed = explorer::folder_at(point).ok().flatten().is_some();
        self.probing_hover.set(false);
        self.explorer_hover.set(Some(ExplorerHover {
            at: Instant::now(),
            point,
            hit,
            allowed,
        }));
        // A release can be pumped reentrantly by UIA. Give OLE another turn
        // once the provider call has unwound; only that turn commits the drop.
        let release = self.release.lock().unwrap();
        if release.at.is_some() && !release.resolved {
            wake_drag(unsafe { GetCurrentThreadId() });
        }
        allowed
    }

    fn resolve_drop(&self, point: Point) -> HRESULT {
        let thread_id = unsafe { GetCurrentThreadId() };
        if require_default_desktop(thread_id).is_err() {
            return DRAGDROP_S_CANCEL;
        }
        // The ordered button-up already carries the host's acknowledged
        // physical point. Explorer must never resolve an earlier hover point.
        let hit = hit_window(point);
        if !hit.is_invalid() && explorer_window(hit) {
            // Resolve the latched release position on the OLE apartment, not
            // the member input task. Files owns the copy from this point on.
            if let Ok(Some(directory)) = explorer::folder_at(point)
                && hit_window(point) == hit
                && require_default_desktop(thread_id).is_ok()
                && !self.cancel.is_cancelled()
                && !self.gesture.is_cancelled()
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
                if effect.contains(DROPEFFECT_COPY)
                    && !self.cancel.is_cancelled()
                    && !self.gesture.is_cancelled()
                {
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
        // Keep the lookup throttle across OLE's target transitions. The
        // cached result is keyed to the hit HWND and never used at release.
        Ok(())
    }

    fn DragLeaveTarget(&self) -> Result<()> {
        self.target.set(HWND::default());
        self.feedback.set(None);

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn cancelled_latched_release_discards_but_accepted_staging_keeps_its_cleanup() {
        let discard = || Box::new(|| {}) as Box<dyn FnOnce() + Send>;
        let mut release = Release {
            at: Some(Point::new(42, 7)),
            resolved: false,
            ended: false,
            discard: Some(discard()),
        };
        assert!(release.end(false, false).is_some());
        assert!(release.ended);
        assert!(release.discard.is_none());

        release.ended = false;
        release.discard = Some(discard());
        assert!(release.end(true, true).is_none());
        assert!(release.ended);
        assert!(release.discard.is_some());

        release.at = None;
        assert!(release.end(false, false).is_none());
        assert!(release.discard.is_some(), "a late release must still be discarded");
    }

    #[test]
    fn post_drop_sta_cutoff_bounds_accepted_and_cancelled_drags() {
        assert!(!post_drop_timed_out(
            Duration::from_secs(4),
            Duration::from_secs(4),
            false,
            false,
        ));
        assert!(post_drop_timed_out(
            Duration::from_secs(5),
            Duration::from_secs(5),
            false,
            false,
        ));
        assert!(!post_drop_timed_out(
            Duration::from_secs(30),
            Duration::from_secs(30),
            true,
            false,
        ));
        assert!(!post_drop_timed_out(
            STAGE_INACTIVITY_TIMEOUT - Duration::from_secs(1),
            STAGE_INACTIVITY_TIMEOUT - Duration::from_secs(1),
            true,
            false,
        ));
        assert!(post_drop_timed_out(
            STAGE_INACTIVITY_TIMEOUT,
            STAGE_INACTIVITY_TIMEOUT,
            true,
            false,
        ));
        assert!(post_drop_timed_out(
            POST_DROP_STALLED_TIMEOUT,
            Duration::from_secs(1),
            true,
            false,
        ));
        // Active staging and streaming enforce their own inactivity limits.
        assert!(!post_drop_timed_out(
            POST_DROP_STALLED_TIMEOUT + Duration::from_secs(60),
            STAGE_INACTIVITY_TIMEOUT + Duration::from_secs(60),
            true,
            true,
        ));
        // A cancelled drop is never extended by active_io.
        assert!(post_drop_timed_out(
            Duration::from_secs(5),
            Duration::from_secs(5),
            false,
            true,
        ));
    }

    #[test]
    fn apartment_lifetime_drop_does_not_post_quit_after_sta_exit() {
        // Case A: STA exits first (e.g. timeout); subsequent ApartmentLifetime::drop
        // must never post WM_QUIT to the exited/recyclable thread ID.
        let (tx, rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let tid = unsafe { GetCurrentThreadId() };
            let mut msg = MSG::default();
            unsafe {
                let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
            }
            let stopping = Arc::new(AtomicBool::new(false));
            let (state, exit_guard) = register_apartment(tid, &stopping);
            let lifetime = ApartmentLifetime {
                thread_id: tid,
                stopping: stopping.clone(),
            };
            drop(exit_guard);
            tx.send((lifetime, state)).unwrap();
            done_rx.recv().unwrap();
            let mut saw_quit = false;
            unsafe {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    if msg.message == WM_QUIT {
                        saw_quit = true;
                    }
                }
            }
            assert!(
                !saw_quit,
                "WM_QUIT must not be posted after STA exit guard dropped"
            );
        });
        let (lifetime, state) = rx.recv().unwrap();
        assert!(lifetime.stopping.load(Ordering::Acquire));
        assert!(!state.post_message_if_alive(WM_QUIT));
        drop(lifetime);
        done_tx.send(()).unwrap();
        handle.join().unwrap();

        // Case B: While STA is alive, ApartmentLifetime::drop delivers WM_QUIT.
        let (live_tx, live_rx) = mpsc::channel();
        let live_handle = thread::spawn(move || {
            let tid = unsafe { GetCurrentThreadId() };
            let mut msg = MSG::default();
            unsafe {
                let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
            }
            let stopping = Arc::new(AtomicBool::new(false));
            let (_state, _exit_guard) = register_apartment(tid, &stopping);
            let lifetime = ApartmentLifetime {
                thread_id: tid,
                stopping: stopping.clone(),
            };
            live_tx.send(lifetime).unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut saw_quit = false;
            while Instant::now() < deadline && !saw_quit {
                unsafe {
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        if msg.message == WM_QUIT {
                            saw_quit = true;
                            break;
                        }
                    }
                    if !saw_quit {
                        let _ = MsgWaitForMultipleObjects(None, false, 20, QS_ALLINPUT);
                    }
                }
            }
            assert!(saw_quit, "live STA thread should receive WM_QUIT on drop");
        });
        let live_lifetime = live_rx.recv().unwrap();
        drop(live_lifetime);
        live_handle.join().unwrap();
    }
}

#![cfg(windows)]

use std::{
    cell::{Cell, RefCell},
    ffi::c_void,
    io,
    mem::size_of,
    ptr::{null, null_mut},
    slice,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::Instant,
};

use tokio::sync::mpsc::{Receiver, Sender, channel};
use tokio_util::sync::CancellationToken;
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM},
    Graphics::Gdi::{
        AC_SRC_ALPHA, AC_SRC_OVER, ANTIALIASED_QUALITY, BI_RGB, BITMAPINFO, BITMAPINFOHEADER,
        BLENDFUNCTION, BeginPaint, CLIP_DEFAULT_PRECIS, ClientToScreen, CreateCompatibleDC,
        CreateDIBSection, CreateFontW, DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS, DT_CENTER,
        DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject,
        DrawTextW, EndPaint, FW_MEDIUM, FW_NORMAL, GdiFlush, GetDC, GetMonitorInfoW, HBITMAP, HDC,
        HFONT, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow, OUT_DEFAULT_PRECIS,
        PAINTSTRUCT, ReleaseDC, ScreenToClient, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
    },
    System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentThreadId},
    UI::{
        Controls::WM_MOUSELEAVE,
        HiDpi::GetDpiForWindow,
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, GetKeyState, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_CONTROL,
            VK_F11, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU, VK_OEM_3, VK_PAUSE,
            VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT, VK_SNAPSHOT,
        },
        WindowsAndMessaging::{
            CREATESTRUCTW, CW_USEDEFAULT, CallNextHookEx, CreateWindowExW, DefWindowProcW,
            DestroyWindow, DispatchMessageW, GWL_STYLE, GWLP_USERDATA, GetClientRect, GetCursorPos,
            GetMessageW, GetWindowLongPtrW, GetWindowPlacement, HHOOK, HTCLIENT, HWND_TOP,
            IDC_ARROW, IsIconic, IsWindowVisible, KBDLLHOOKSTRUCT, KillTimer, LLKHF_EXTENDED,
            LLKHF_INJECTED, LoadCursorW, MA_NOACTIVATE, MSG, PostMessageW, PostQuitMessage,
            RegisterClassW, SW_HIDE, SW_SHOW, SW_SHOWNOACTIVATE, SWP_FRAMECHANGED, SWP_NOACTIVATE,
            SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SetCursor, SetTimer,
            SetWindowLongPtrW, SetWindowPlacement, SetWindowPos, SetWindowTextW, SetWindowsHookExW,
            ShowWindow, ULW_ALPHA, UnhookWindowsHookEx, UnregisterClassW, UpdateLayeredWindow,
            WH_KEYBOARD_LL, WINDOWPLACEMENT, WM_APP, WM_CANCELMODE, WM_CAPTURECHANGED, WM_CLOSE,
            WM_DESTROY, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_ENTERMENULOOP, WM_ENTERSIZEMOVE,
            WM_ERASEBKGND, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS, WM_LBUTTONDOWN, WM_LBUTTONUP,
            WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEHWHEEL, WM_MOUSEMOVE,
            WM_MOUSEWHEEL, WM_MOVE, WM_NCCREATE, WM_NCDESTROY, WM_PAINT, WM_RBUTTONDOWN,
            WM_RBUTTONUP, WM_SETCURSOR, WM_SETFOCUS, WM_SHOWWINDOW, WM_SIZE, WM_SYSKEYDOWN,
            WM_SYSKEYUP, WM_TIMER, WM_WINDOWPOSCHANGED, WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSW,
            WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_OVERLAPPEDWINDOW, WS_POPUP,
            WS_VISIBLE, WindowFromPoint,
        },
    },
};

use crate::{
    native_desktop_input::StreamInputSuspension, windows_desktop_input::keymap::ScanCode,
    windows_service::user_bridge::ViewerInputLease,
};

use super::{
    Codec, DisplayTopology, MouseButton, PlaybackStatus, ViewerEvent,
    cursor_sync::{CursorUpdate, EffectiveCursor, ViewerCursorState, WinCursorHandle},
    display_routing::next_display_id,
    immersive_keys::{
        ImmersiveKeyState, LlKeyDecision, PhysicalModifiers, decide_ll_keyboard_event,
    },
    viewer_input::{Boundary, LocalAction, LocalKey, ViewerInputState},
    viewer_overlay::{
        ButtonTone, OverlayAction, OverlayDisplay, OverlayHit, OverlayLayout, OverlayState,
        PixelRect, apply_overlay_hit, format_overlay_telemetry, letterbox_rect,
        normalize_video_point, overlay_hit_patch,
    },
    viewer_prefs::{ViewerPrefs, ViewerPrefsPatch},
    windows_evidence::{PaintPoint, Timeline, micros},
};

const WM_STREAM_SYNC: u32 = WM_APP + 1;
const WM_STREAM_TITLE_LIVE: u32 = WM_APP + 2;
/// A host cursor update is waiting in `PresentationSlot::cursor`.
const WM_STREAM_CURSOR: u32 = WM_APP + 3;
/// The Immersive low-level hook saw `Ctrl+Alt+~`; handled on the window proc.
const WM_STREAM_IMMERSIVE_ESCAPE: u32 = WM_APP + 4;
/// Hide the viewer window and release input/hooks without destroying the HWND yet
/// (used while `HwPresenter` still owns the DXGI swap chain on the decode worker).
const WM_STREAM_HIDE: u32 = WM_APP + 5;
/// `HC_ACTION`: the hook code carrying a real keyboard event.
const HC_ACTION: i32 = 0;
const EVENT_CAPACITY: usize = 256;
/// Reserve a small slice of the event queue so high-rate pointer moves cannot
/// starve key-up/button-up events or local control signals.
const DEFAULT_WINDOW_WIDTH: i32 = 1280;
const DEFAULT_WINDOW_HEIGHT: i32 = 760;

/// Legacy BGRA container retained for compatibility with unit tests and offline probes.
/// The live zero-copy viewer never allocates or blits CPU BGRA frames.
pub struct BgraFrame {
    pub sequence: u64,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub pixels: Vec<u8>,
}

impl BgraFrame {
    pub fn validate(&self) -> io::Result<()> {
        let min_stride = self
            .width
            .checked_mul(4)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "frame width overflow"))?;
        if self.width == 0 || self.height == 0 || self.stride < min_stride || self.stride % 4 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid BGRA frame geometry",
            ));
        }
        let needed = (self.stride as usize)
            .checked_mul(self.height as usize)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "frame byte size overflow")
            })?;
        if self.pixels.len() < needed {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated BGRA frame buffer",
            ));
        }
        Ok(())
    }

    pub fn desktop_picture(&mut self, codec: Codec, expected: (u32, u32)) -> io::Result<()> {
        self.validate()?;
        let (expected_width, expected_height) = expected;
        if expected_width == 0 || expected_height == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid expected desktop dimensions",
            ));
        }
        if (self.width, self.height) == (expected_width, expected_height) {
            return Ok(());
        }
        if codec == Codec::Av1
            && self.width >= expected_width
            && self.height >= expected_height
            && self.width - expected_width < 64
            && self.height - expected_height < 64
        {
            self.width = expected_width;
            self.height = expected_height;
            self.pixels
                .truncate(self.stride as usize * self.height as usize);
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "desktop frame was {}x{}, expected {}x{}",
                self.width, self.height, expected_width, expected_height
            ),
        ))
    }
}

type PointerSlot = Arc<Mutex<Option<(u64, ViewerEvent, Instant)>>>;

pub(super) enum WindowSignal {
    Pointer(PointerSlot),
    Visibility(bool),
    Focus(bool),
    Input {
        generation: u64,
        event: ViewerEvent,
        created: Instant,
    },
    Resized {
        width: u32,
        height: u32,
    },
    UpdatePrefs(ViewerPrefsPatch),
    /// Viewer picked a host display (`Ctrl+Shift+D` or the overlay bar).
    SelectDisplay(u32),
    /// Physical size of the monitor currently hosting the viewer window.
    ClientMonitor {
        width: u32,
        height: u32,
    },
    /// User pressed the floating overlay `Ctrl+Alt+Del` button.
    SendCtrlAltDel,
}

/// How long an optimistic display selection is shown before the host's
/// `DisplaysUpdated` confirmation is required.
const DISPLAY_PENDING: std::time::Duration = std::time::Duration::from_secs(4);

/// Physical resolution of the monitor that currently hosts `window`.
fn monitor_size_of(window: HWND) -> Option<(u32, u32)> {
    if window.is_null() {
        return None;
    }
    // The host picks modes in physical pixels; query the monitor rectangle
    // in the same space regardless of this thread's DPI awareness.
    let _physical = crate::windows_desktop_input::PhysicalPixels::enter().ok()?;
    let monitor = unsafe { MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST) };
    if monitor.is_null() {
        return None;
    }
    let mut info: MONITORINFO = unsafe { std::mem::zeroed() };
    info.cbSize = size_of::<MONITORINFO>() as u32;
    if unsafe { GetMonitorInfoW(monitor, &mut info) } == 0 {
        return None;
    }
    let width = u32::try_from(info.rcMonitor.right - info.rcMonitor.left).ok()?;
    let height = u32::try_from(info.rcMonitor.bottom - info.rcMonitor.top).ok()?;
    (width > 0 && height > 0).then_some((width, height))
}

/// Dropped after the window thread joins, or on any failure to spawn it.
pub(super) enum ViewerInputSuspension {
    Direct { _guard: StreamInputSuspension },
    Service { _lease: ViewerInputLease },
}

pub(super) struct ViewerWindow {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<io::Result<()>>>,
    _input_suspension: Option<ViewerInputSuspension>,
}

#[derive(Clone)]
pub(super) struct WindowPresentation {
    shared: Arc<Shared>,
}

struct Shared {
    state: Mutex<PresentationSlot>,
    client_size: AtomicU64,
    stop: CancellationToken,
    closed: CancellationToken,
    /// Only set to `true` by `ViewerWindow::close()` / `join()` / `Drop` once any
    /// `HwPresenter` bound to this HWND has been dropped. User close requests
    /// (`WM_CLOSE` before this flag is set) hide the window and cancel `closed`,
    /// letting the player tear down the swap chain before `DestroyWindow` runs.
    destroy_allowed: AtomicBool,
    playback: PlaybackStatus,
}

impl Shared {
    fn lock_state(&self) -> MutexGuard<'_, PresentationSlot> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[derive(Default)]
struct PresentationSlot {
    window: usize,
    prefs: ViewerPrefs,
    generation: u64,
    /// Incremented only when a new stream/reconnect starts (not on in-session
    /// media epoch resets), so hardware cursor shape persists across IDR resets.
    stream_generation: u64,
    live: bool,
    minimized: bool,
    shown: Option<PresentedMeta>,
    paint_trace: Option<(tokio::time::Instant, Timeline<PaintPoint>)>,
    /// Host cursor updates not yet applied by the window thread (coalesced).
    cursor: Option<CursorUpdate>,
}

#[derive(Clone, Copy)]
struct PresentedMeta {
    sequence: u64,
    width: u32,
    height: u32,
}

impl PresentationSlot {
    fn bump_generation(&mut self) -> (u64, Option<Timeline<PaintPoint>>) {
        self.generation += 1;
        self.stream_generation += 1;
        self.live = false;
        self.shown = None;
        self.cursor = None;
        (self.generation, self.paint_trace.take().map(|(_, t)| t))
    }

    fn restart_epoch(&mut self) -> u64 {
        self.generation += 1;
        self.live = false;
        self.shown = None;
        self.generation
    }

    fn take_cursor(&mut self, applied_generation: u64) -> CursorDelivery {
        CursorDelivery {
            stream_generation: self.stream_generation,
            reset: applied_generation != self.stream_generation,
            update: self.cursor.take(),
        }
    }
}

struct CursorDelivery {
    stream_generation: u64,
    reset: bool,
    update: Option<CursorUpdate>,
}

impl CursorDelivery {
    fn apply(self, cursor: &mut ViewerCursorState) {
        if self.reset {
            cursor.reset_remote();
        }
        if let Some(update) = self.update {
            cursor.apply_remote_update(&update);
        }
    }
}

fn pack_size(width: u32, height: u32) -> u64 {
    ((width as u64) << 32) | (height as u64)
}

fn unpack_size(packed: u64) -> (u32, u32) {
    ((packed >> 32) as u32, packed as u32)
}

impl ViewerWindow {
    pub fn spawn(
        title: &str,
        playback: PlaybackStatus,
        initial_prefs: ViewerPrefs,
        show_overlay: bool,
        input_suspension: Option<ViewerInputSuspension>,
    ) -> io::Result<(Self, Receiver<WindowSignal>)> {
        let shared = Arc::new(Shared {
            state: Mutex::new(PresentationSlot {
                prefs: initial_prefs,
                ..PresentationSlot::default()
            }),
            client_size: AtomicU64::new(pack_size(
                DEFAULT_WINDOW_WIDTH as u32,
                DEFAULT_WINDOW_HEIGHT as u32,
            )),
            stop: CancellationToken::new(),
            closed: CancellationToken::new(),
            destroy_allowed: AtomicBool::new(false),
            playback,
        });
        let (events_tx, events_rx) = channel(EVENT_CAPACITY);
        let (started_tx, started_rx) = mpsc::sync_channel(1);
        let thread_shared = shared.clone();
        let title_wide = wide(title);
        let waiting_wide = wide(&format!("{title} — 等待实时画面"));
        let thread = thread::Builder::new()
            .name("miocube-desktop-viewer".into())
            .spawn(move || {
                let result = run_window(
                    thread_shared.clone(),
                    events_tx,
                    show_overlay,
                    title_wide,
                    waiting_wide,
                    started_tx,
                );
                thread_shared.stop.cancel();
                thread_shared.closed.cancel();
                result
            })?;
        match started_rx.recv() {
            Ok(Ok(())) => Ok((
                Self {
                    shared,
                    thread: Some(thread),
                    _input_suspension: input_suspension,
                },
                events_rx,
            )),
            Ok(Err(error)) => {
                let _ = thread.join();
                Err(error)
            }
            Err(_) => {
                let result = thread
                    .join()
                    .map_err(|_| io::Error::other("viewer window thread panicked"))?;
                result.and(Err(io::Error::other("viewer window exited before ready")))
            }
        }
    }

    pub(super) fn minimized(&self) -> bool {
        self.shared.lock_state().minimized
    }

    pub fn hwnd(&self) -> isize {
        self.shared.lock_state().window as isize
    }

    pub fn client_size(&self) -> (u32, u32) {
        unpack_size(self.shared.client_size.load(Ordering::Acquire))
    }

    /// Physical monitor resolution of the viewer window (for host `UseClient` mode).
    pub fn monitor_size(&self) -> Option<(u32, u32)> {
        let hwnd = self.shared.lock_state().window;
        monitor_size_of(hwnd as HWND)
    }

    pub fn closed(&self) -> CancellationToken {
        self.shared.closed.clone()
    }

    pub fn presentation(&self) -> WindowPresentation {
        WindowPresentation {
            shared: self.shared.clone(),
        }
    }

    pub fn set_prefs(&self, prefs: ViewerPrefs) {
        let hwnd = {
            let mut slot = self.shared.lock_state();
            if slot.prefs == prefs {
                return;
            }
            slot.prefs = prefs;
            slot.window
        };
        if hwnd != 0 {
            unsafe {
                let _ = PostMessageW(hwnd as HWND, WM_STREAM_SYNC, 0, 0);
            }
        }
    }

    /// Queue a host cursor update for the window thread. Updates coalesce, so
    /// the latest visibility and shape always win and nothing is dropped.
    pub fn apply_cursor(&self, update: CursorUpdate) {
        let hwnd = {
            let mut slot = self.shared.lock_state();
            match slot.cursor.as_mut() {
                Some(pending) => pending.merge(update),
                None => slot.cursor = Some(update),
            }
            slot.window
        };
        if hwnd != 0 {
            unsafe {
                let _ = PostMessageW(hwnd as HWND, WM_STREAM_CURSOR, 0, 0);
            }
        }
    }

    pub fn start_paint_trace(&self, started: tokio::time::Instant) {
        self.shared.lock_state().paint_trace = Some((started, Timeline::new()));
    }

    pub fn next_generation(&self) -> io::Result<(u64, Option<Timeline<PaintPoint>>)> {
        let (generation, trace, hwnd) = {
            let mut slot = self.shared.lock_state();
            let (generation, trace) = slot.bump_generation();
            (generation, trace, slot.window)
        };
        if hwnd != 0 && unsafe { PostMessageW(hwnd as HWND, WM_STREAM_SYNC, 0, 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((generation, trace))
    }

    pub fn restart_epoch(&self) -> io::Result<u64> {
        let (generation, hwnd) = {
            let mut slot = self.shared.lock_state();
            let generation = slot.restart_epoch();
            (generation, slot.window)
        };
        if hwnd != 0 && unsafe { PostMessageW(hwnd as HWND, WM_STREAM_SYNC, 0, 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(generation)
    }

    /// Immediately hide the viewer window, remove any low-level keyboard hook,
    /// and release local input without destroying the HWND yet. Call this while
    /// tearing down a D3D11/DXGI presenter bound to the HWND, then call `close`
    /// or `join` once the presenter has been dropped.
    pub fn prepare_close(&self) {
        self.shared.stop.cancel();
        let hwnd = self.shared.lock_state().window;
        if hwnd != 0 {
            unsafe {
                let _ = PostMessageW(hwnd as HWND, WM_STREAM_HIDE, 0, 0);
            }
        }
    }

    pub fn close(&self) {
        self.shared.destroy_allowed.store(true, Ordering::Release);
        self.shared.stop.cancel();
        let hwnd = self.shared.lock_state().window;
        if hwnd != 0 {
            unsafe {
                let _ = PostMessageW(hwnd as HWND, WM_CLOSE, 0, 0);
            }
        }
    }

    pub fn join(mut self) -> io::Result<()> {
        self.close();
        match self.thread.take() {
            Some(thread) => thread
                .join()
                .map_err(|_| io::Error::other("viewer window thread panicked"))?,
            None => Ok(()),
        }
    }
}

impl Drop for ViewerWindow {
    fn drop(&mut self) {
        self.close();
        if let Some(thread) = self.thread.take() {
            let suspension = self._input_suspension.take();
            let reap = move || {
                let _ = thread.join();
                drop(suspension);
            };
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn_blocking(reap);
            } else {
                reap();
            }
        }
    }
}

impl WindowPresentation {
    pub fn client_size(&self) -> (u32, u32) {
        unpack_size(self.shared.client_size.load(Ordering::Acquire))
    }

    pub fn presented_sequence(&self, generation: u64) -> Option<u64> {
        let slot = self.shared.lock_state();
        (slot.generation == generation)
            .then_some(slot.shown.map(|meta| meta.sequence))
            .flatten()
    }

    /// Record a GPU-presented frame from the decode worker.
    /// Does not perform any per-frame GDI repaint or Win32 PostMessage on steady-state live frames.
    pub fn record_presented(
        &self,
        generation: u64,
        sequence: u64,
        visible_size: (u32, u32),
        decode_started: Instant,
    ) -> bool {
        let (accepted, became_live, hwnd) = {
            let mut slot = self.shared.lock_state();
            if slot.generation != generation || slot.minimized {
                return false;
            }
            let was_live = slot.live;
            slot.live = true;
            slot.shown = Some(PresentedMeta {
                sequence,
                width: visible_size.0,
                height: visible_size.1,
            });
            self.shared.playback.presented(decode_started);
            if let Some((started, trace)) = &mut slot.paint_trace {
                trace.record(PaintPoint {
                    sequence,
                    viewer_paint_us: micros(started.elapsed()),
                });
            }
            (true, !was_live, slot.window)
        };
        if became_live && hwnd != 0 {
            unsafe {
                let _ = PostMessageW(hwnd as HWND, WM_STREAM_TITLE_LIVE, 0, 0);
            }
        }
        accepted
    }
}

struct WindowState {
    pointer_slot: RefCell<Option<PointerSlot>>,
    shared: Arc<Shared>,
    events: Sender<WindowSignal>,
    show_overlay: bool,
    video_hwnd: Cell<HWND>,
    overlay_hwnd: Cell<HWND>,
    title: Vec<u16>,
    waiting_title: Vec<u16>,
    generation: Cell<u64>,
    stream_generation: Cell<u64>,
    tracking_mouse: Cell<bool>,
    overlay_tracking_mouse: Cell<bool>,
    input: RefCell<ViewerInputState>,
    overlay: RefCell<OverlayState>,
    overlay_layout: RefCell<Option<OverlayLayout>>,
    overlay_hovered: Cell<Option<OverlayHit>>,
    overlay_pressed: Cell<Option<OverlayHit>>,
    overlay_visible: Cell<bool>,
    overlay_last_telemetry: RefCell<String>,
    /// Optimistic display choice awaiting the host's confirmation.
    pending_display: Cell<Option<(u32, Instant)>>,
    /// Last monitor size reported to the session (for `UseClient`).
    monitor_size: Cell<Option<(u32, u32)>>,
    windowed: Cell<Option<(isize, WINDOWPLACEMENT)>>,
    error: RefCell<Option<io::Error>>,
    /// Shared `IDC_ARROW`: the local cursor restored outside the video.
    arrow: Cell<*mut c_void>,
    /// Viewport/focus/overlay-aware synced remote cursor state.
    cursor: RefCell<ViewerCursorState>,
    /// Current remote shape. Dropped (DestroyIcon) when replaced or on teardown.
    cursor_handle: RefCell<Option<WinCursorHandle>>,
    /// Optional immersive system-key routing (hook-side state machine).
    immersive: RefCell<ImmersiveKeyState>,
    /// `Ctrl+Alt+~` left Immersive until focus returns or the pref is toggled.
    immersive_escaped: Cell<bool>,
    immersive_pref_seen: Cell<bool>,
    /// Installed `WH_KEYBOARD_LL` hook; only while Immersive is on and focused.
    ll_hook: Cell<HHOOK>,
}

thread_local! {
    /// The viewer window state served by this thread's `WH_KEYBOARD_LL` hook.
    /// Low-level hooks are called on the installing thread, so a thread-local
    /// is enough and needs no locking.
    static HOOK_STATE: Cell<*const WindowState> = const { Cell::new(null()) };
}

impl Drop for WindowState {
    fn drop(&mut self) {
        // A panic or early return must never leave an `HHOOK` installed or
        // `HOOK_STATE` pointing at this freed state.
        self.uninstall_hook();
    }
}

impl WindowState {
    fn fail(&self, error: io::Error) {
        let mut slot = self.error.borrow_mut();
        if slot.is_none() {
            *slot = Some(error);
        }
        self.shared.stop.cancel();
    }

    fn emit_input(&self, event: ViewerEvent) {
        let is_pointer = matches!(event, ViewerEvent::Pointer { .. });
        let signal = if is_pointer {
            let generation = self.generation.get();
            let mut pending = self.pointer_slot.borrow_mut();
            if let Some(slot) = pending.as_ref() {
                let mut point = slot.lock().unwrap();
                if point.as_ref().is_some_and(|(old, _, _)| *old == generation) {
                    *point = Some((generation, event, Instant::now()));
                    return;
                }
            }
            let slot = Arc::new(Mutex::new(Some((generation, event, Instant::now()))));
            *pending = Some(slot.clone());
            WindowSignal::Pointer(slot)
        } else {
            self.pointer_slot.borrow_mut().take();
            WindowSignal::Input {
                generation: self.generation.get(),
                event,
                created: Instant::now(),
            }
        };
        match self.events.try_send(signal) {
            Ok(()) => {}
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                // Player has already stopped consuming window signals; do not
                // surface a spurious fatal error during teardown.
                self.shared.stop.cancel();
            }
            Err(error) => {
                self.fail(io::Error::other(format!(
                    "desktop input queue failed: {error}"
                )));
            }
        }
    }

    fn emit_signal(&self, signal: WindowSignal) {
        self.pointer_slot.borrow_mut().take();
        if let Err(tokio::sync::mpsc::error::TrySendError::Full(_)) = self.events.try_send(signal) {
            // Control headroom should prevent saturation; only surface when the
            // player stops draining signals completely.
            self.fail(io::Error::other("desktop control queue saturated"));
        }
    }

    fn hide_for_teardown(&self, window: HWND) {
        self.cursor.borrow_mut().set_window_focused(false);
        self.immersive_escaped.set(true);
        self.sync_immersive();
        self.release(Boundary::StreamEnded);
        let overlay = self.overlay_hwnd.get();
        if !overlay.is_null() {
            unsafe {
                ShowWindow(overlay, SW_HIDE);
            }
        }
        self.overlay_visible.set(false);
        if !window.is_null() {
            unsafe {
                ShowWindow(window, SW_HIDE);
            }
        }
    }

    /// Handle a close request on the main video window (`WM_CLOSE`).
    /// Destroys `window` only once `destroy_allowed` is set (after any
    /// `HwPresenter` bound to this HWND has been dropped); otherwise hides the
    /// window immediately and cancels `stop` + `closed` so the player tears
    /// down the swap chain before calling `ViewerWindow::close()`.
    /// Returns `true` when destruction was already permitted.
    fn handle_close(&self, window: HWND) -> bool {
        if self.shared.destroy_allowed.load(Ordering::Acquire) {
            if !window.is_null() {
                unsafe {
                    DestroyWindow(window);
                }
            }
            true
        } else {
            // User requested close (title-bar X, Alt+F4, or Disconnect button) while
            // the D3D11 presenter may still own a DXGI swap chain bound to this HWND.
            // Hide the window immediately and notify the player via `closed`; the
            // player drops `HwPresenter` first and then calls `ViewerWindow::close()`.
            self.hide_for_teardown(window);
            self.shared.stop.cancel();
            self.shared.closed.cancel();
            false
        }
    }

    /// Handle `OverlayAction::Disconnect` from the floating overlay bar.
    /// Routes through `destroy_allowed` deferral (never calling
    /// `DestroyWindow(video)` directly while `HwPresenter` may still own a DXGI
    /// swap chain bound to `video`). Once `destroy_allowed` is already set,
    /// posts `WM_CLOSE` to avoid destroying the owned overlay re-entrantly from
    /// its own `WM_LBUTTONUP` handler.
    fn handle_disconnect(&self, video: HWND) -> bool {
        if self.shared.destroy_allowed.load(Ordering::Acquire) {
            if !video.is_null() {
                unsafe {
                    let _ = PostMessageW(video, WM_CLOSE, 0, 0);
                }
            }
            true
        } else {
            self.handle_close(video)
        }
    }

    fn release(&self, boundary: Boundary) {
        for event in self.input.borrow_mut().boundary(boundary) {
            self.emit_input(event);
        }
    }

    fn current_prefs(&self) -> ViewerPrefs {
        self.shared.lock_state().prefs
    }

    fn video_rect(&self, window: HWND) -> Option<PixelRect> {
        let mut client = RECT::default();
        if unsafe { GetClientRect(window, &mut client) } == 0 {
            return None;
        }
        let client_w = client.right - client.left;
        let client_h = client.bottom - client.top;
        if client_w <= 0 || client_h <= 0 {
            return None;
        }
        let slot = self.shared.lock_state();
        if !slot.live || slot.generation != self.generation.get() {
            return None;
        }
        let meta = slot.shown?;
        Some(letterbox_rect(
            client_w as u32,
            client_h as u32,
            meta.width,
            meta.height,
        ))
    }

    fn pointer(&self, window: HWND, point: POINT) -> bool {
        let Some(rect) = self.video_rect(window) else {
            return false;
        };
        if !self.cursor.borrow().window_focused {
            return false;
        }
        let inside = rect.contains(point.x, point.y);
        let any_held = {
            let input = self.input.borrow();
            input.button_held(MouseButton::Left)
                || input.button_held(MouseButton::Middle)
                || input.button_held(MouseButton::Right)
                || input.button_held(MouseButton::X1)
                || input.button_held(MouseButton::X2)
        };
        if !inside && !any_held {
            return false;
        }
        let Some((x, y)) = normalize_video_point(point.x, point.y, rect) else {
            return false;
        };
        self.emit_input(ViewerEvent::Pointer { x, y });
        true
    }

    /// Whether the OS pointer is over the video viewport itself (the live,
    /// letterboxed picture), not the overlay, other windows or the borders.
    fn pointer_over_viewport(&self, window: HWND) -> bool {
        let Some(rect) = self.video_rect(window) else {
            return false;
        };
        let mut point = POINT::default();
        if unsafe { GetCursorPos(&mut point) } == 0 || unsafe { WindowFromPoint(point) } != window {
            return false;
        }
        let converted = unsafe { ScreenToClient(window, &mut point) } != 0;
        converted && rect.contains(point.x, point.y)
    }

    fn pointer_over_overlay(&self) -> bool {
        let overlay = self.overlay_hwnd.get();
        if overlay.is_null() || !self.overlay_visible.get() {
            return false;
        }
        let mut point = POINT::default();
        unsafe { GetCursorPos(&mut point) != 0 && WindowFromPoint(point) == overlay }
    }

    /// Recompute viewport/overlay flags and return the cursor the pointer
    /// should show right now. The local pointer is never moved.
    fn effective_cursor(&self, window: HWND) -> EffectiveCursor {
        let inside = self.pointer_over_viewport(window);
        let over_overlay = self.pointer_over_overlay();
        let mut cursor = self.cursor.borrow_mut();
        cursor.set_in_viewport(inside);
        cursor.set_overlay_hovered(over_overlay)
    }

    fn set_effective_cursor(&self, effective: EffectiveCursor) {
        let raw = match effective {
            EffectiveCursor::RemoteShape => self
                .cursor_handle
                .borrow()
                .as_ref()
                .map_or(self.arrow.get(), |handle| handle.as_raw()),
            EffectiveCursor::Hidden => null_mut(),
            EffectiveCursor::LocalDefault => self.arrow.get(),
        };
        unsafe {
            SetCursor(raw);
        }
    }

    /// Apply the effective cursor immediately (no mouse move needed) when the
    /// pointer is inside this window's client area; elsewhere the owning
    /// window restores its own cursor through `WM_SETCURSOR`.
    fn refresh_cursor(&self, window: HWND) {
        let effective = self.effective_cursor(window);
        let mut point = POINT::default();
        let mut client = RECT::default();
        let over_client = unsafe {
            GetCursorPos(&mut point) != 0
                && (WindowFromPoint(point) == window || self.pointer_over_overlay())
                && ScreenToClient(window, &mut point) != 0
                && GetClientRect(window, &mut client) != 0
                && point.x >= client.left
                && point.x < client.right
                && point.y >= client.top
                && point.y < client.bottom
        };
        if over_client {
            if self.pointer_over_overlay() {
                unsafe {
                    SetCursor(self.arrow.get());
                }
            } else {
                self.set_effective_cursor(effective);
            }
        }
    }

    /// The expanded escape bar hands the pointer back to local Windows: mirror
    /// the overlay display into the cursor state and apply it immediately.
    fn sync_escape_bar_cursor(&self, window: HWND) {
        let open = self.overlay.borrow().display() == OverlayDisplay::ExpandedBar;
        self.cursor.borrow_mut().set_escape_bar_open(open);
        self.refresh_cursor(window);
    }

    /// Both messages are wakeups: adoption and draining must sample the
    /// same stream generation, before touching any window-owned cursor state.
    fn sync_cursor(&self, window: HWND) {
        let mut delivery = self
            .shared
            .lock_state()
            .take_cursor(self.stream_generation.get());
        if !delivery.reset && delivery.update.is_none() {
            return;
        }
        self.stream_generation.set(delivery.stream_generation);
        let mut replace_shape = delivery.reset;
        let mut handle = None;
        if let Some(update) = delivery.update.as_mut() {
            replace_shape |= update.clear_shape || update.shape.is_some();
            if let Some(shape) = update.shape.as_ref() {
                match WinCursorHandle::from_shape(shape) {
                    Ok(created) => handle = Some(created),
                    Err(_) => {
                        // Fall back to the local arrow, never a stale image.
                        update.shape = None;
                        update.clear_shape = true;
                    }
                }
            }
        }
        delivery.apply(&mut self.cursor.borrow_mut());
        let replaced = if replace_shape {
            self.cursor_handle.replace(handle)
        } else {
            None
        };
        self.refresh_cursor(window);
        // Destroy the superseded HCURSOR only after refreshing the cursor.
        drop(replaced);
    }

    fn set_window_focus(&self, window: HWND, focused: bool) {
        self.cursor.borrow_mut().set_window_focused(focused);
        if focused {
            // A previous escape only lasts until the viewer is focused again.
            self.immersive_escaped.set(false);
        }
        self.sync_immersive();
        self.refresh_cursor(window);
    }

    /// Install or remove the low-level keyboard hook to match: Immersive pref
    /// on, viewer focused, control bar collapsed, and no `Ctrl+Alt+~` escape in effect.
    fn sync_immersive(&self) {
        let pref = self.current_prefs().immersive_keys;
        if self.immersive_pref_seen.replace(pref) != pref {
            self.immersive_escaped.set(false);
        }
        let focused = self.cursor.borrow().window_focused;
        let bar_expanded = self.overlay.borrow().display() == OverlayDisplay::ExpandedBar;
        let wanted = pref && focused && !self.immersive_escaped.get() && !bar_expanded;
        let released = {
            let mut immersive = self.immersive.borrow_mut();
            let mut released = immersive.set_focused(focused);
            released.extend(immersive.set_immersive(wanted));
            released
        };
        if !released.is_empty() {
            // Intercepted keys were forwarded down; send their remote ups.
            self.release(Boundary::LocalControl);
        }
        if wanted {
            self.install_hook();
        } else {
            self.uninstall_hook();
        }
    }

    fn install_hook(&self) {
        if !self.ll_hook.get().is_null() {
            return;
        }
        HOOK_STATE.with(|slot| slot.set(self as *const WindowState));
        // The hook missed every event while uninstalled: start from the real
        // physical modifier state, not the one remembered from before.
        {
            let down = |vk: u16| unsafe { GetAsyncKeyState(vk as i32) } < 0;
            let mut immersive = self.immersive.borrow_mut();
            immersive.reset_modifiers();
            immersive.sync_modifiers(PhysicalModifiers {
                ctrl_left: down(VK_LCONTROL),
                ctrl_right: down(VK_RCONTROL),
                alt_left: down(VK_LMENU),
                alt_right: down(VK_RMENU),
                win_left: down(VK_LWIN),
                win_right: down(VK_RWIN),
                shift_left: down(VK_LSHIFT),
                shift_right: down(VK_RSHIFT),
            });
        }
        let hook = unsafe {
            SetWindowsHookExW(
                WH_KEYBOARD_LL,
                Some(ll_keyboard_proc),
                GetModuleHandleW(null()),
                0,
            )
        };
        if hook.is_null() {
            HOOK_STATE.with(|slot| slot.set(null()));
        }
        self.ll_hook.set(hook);
    }

    fn uninstall_hook(&self) {
        let hook = self.ll_hook.replace(null_mut());
        if !hook.is_null() {
            unsafe {
                UnhookWindowsHookEx(hook);
            }
        }
        // Only clear the slot when it still serves this state.
        HOOK_STATE.with(|slot| {
            if std::ptr::eq(slot.get(), self) {
                slot.set(null());
            }
        });
        // Without the hook the state would go stale (a modifier or the escape
        // key released meanwhile stays "held"), then misfire after reinstall.
        if let Ok(mut immersive) = self.immersive.try_borrow_mut() {
            immersive.reset_modifiers();
        }
    }

    /// `Ctrl+Alt+~`: leave Immersive (the hook goes away at once) so system
    /// keys act locally again. The `沉浸热键` pref is switched off too, so the
    /// control bar and the NSH panel show `已关闭` and refocusing the viewer
    /// does not silently re-enable Immersive.
    fn escape_immersive(&self) {
        self.immersive_escaped.set(true);
        let turned_off = {
            let mut slot = self.shared.lock_state();
            if slot.prefs.immersive_keys {
                slot.prefs.immersive_keys = false;
                true
            } else {
                false
            }
        };
        self.sync_immersive();
        if turned_off {
            self.emit_signal(WindowSignal::UpdatePrefs(ViewerPrefsPatch::ImmersiveKeys(
                false,
            )));
            let video = self.video_hwnd.get();
            if !video.is_null() {
                self.sync_overlay(video, true);
            }
        }
    }

    /// Forward one intercepted system key (Win, Tab/Esc with Alt) to the host.
    fn forward_intercepted_key(&self, scan: u32, extended: bool, down: bool) {
        let scan = ScanCode::from_set1((scan & 0x7f) as u16, extended);
        let Some(usage) = keyboard_page_usage(scan) else {
            return;
        };
        // The hook can re-enter while the input state is borrowed; skip then.
        let Ok(mut input) = self.input.try_borrow_mut() else {
            return;
        };
        let repeat = down && input.key_held(usage);
        let event = input.key(usage, down, repeat);
        drop(input);
        if let Some(event) = event {
            self.emit_input(event);
        }
    }

    fn set_fullscreen(&self, window: HWND, enabled: bool) {
        if enabled {
            if self.windowed.get().is_some() {
                return;
            }
            let style = unsafe { GetWindowLongPtrW(window, GWL_STYLE) };
            let mut placement = WINDOWPLACEMENT {
                length: size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            if unsafe { GetWindowPlacement(window, &mut placement) } == 0 {
                return;
            }
            let monitor = unsafe { MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST) };
            let mut info = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if unsafe { GetMonitorInfoW(monitor, &mut info) } == 0 {
                return;
            }
            self.windowed.set(Some((style, placement)));
            let target = info.rcMonitor;
            unsafe {
                SetWindowLongPtrW(window, GWL_STYLE, style & !(WS_OVERLAPPEDWINDOW as isize));
                SetWindowPos(
                    window,
                    HWND_TOP,
                    target.left,
                    target.top,
                    target.right - target.left,
                    target.bottom - target.top,
                    SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
                );
            }
        } else if let Some((style, placement)) = self.windowed.take() {
            unsafe {
                SetWindowLongPtrW(window, GWL_STYLE, style | (WS_VISIBLE as isize));
                SetWindowPlacement(window, &placement);
                SetWindowPos(
                    window,
                    null_mut(),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
                );
            }
        }
        self.overlay.borrow_mut().set_fullscreen(enabled);
        self.sync_overlay(window, true);
    }

    fn local_action(&self, window: HWND, action: LocalAction) {
        match action {
            LocalAction::None => {}
            LocalAction::ToggleBar => {
                self.release(Boundary::LocalControl);
                self.escape_immersive();
                self.overlay.borrow_mut().toggle_expanded();
                self.overlay_hovered.set(None);
                self.overlay_pressed.set(None);
                self.sync_overlay(window, true);
                // The escape bar hands the pointer back to local Windows.
                self.sync_escape_bar_cursor(window);
            }
            LocalAction::ToggleFullscreen => {
                self.release(Boundary::LocalControl);
                let enabled = !self.input.borrow().fullscreen();
                self.input.borrow_mut().set_fullscreen(enabled);
                self.set_fullscreen(window, enabled);
            }
            LocalAction::NextDisplay => {
                self.release(Boundary::LocalControl);
                let topology = self.shared.playback.snapshot().displays;
                let active = self.effective_display(&topology);
                if let Some(next) = next_display_id(&topology.displays, active) {
                    self.select_display(window, next);
                }
            }
        }
    }

    /// Active host display, preferring an unconfirmed local selection.
    fn effective_display(&self, topology: &DisplayTopology) -> Option<u32> {
        if let Some((id, at)) = self.pending_display.get() {
            if topology.active_display_id == Some(id) || at.elapsed() > DISPLAY_PENDING {
                self.pending_display.set(None);
            } else {
                return Some(id);
            }
        }
        topology.active_display_id
    }

    fn select_display(&self, window: HWND, id: u32) {
        self.pending_display.set(Some((id, Instant::now())));
        self.emit_signal(WindowSignal::SelectDisplay(id));
        self.sync_overlay(window, true);
    }

    /// Report the hosting monitor's physical size when it changed.
    fn report_monitor(&self, window: HWND) {
        let size = monitor_size_of(window);
        if size.is_some() && self.monitor_size.replace(size) != size {
            if let Some((width, height)) = size {
                self.emit_signal(WindowSignal::ClientMonitor { width, height });
            }
        }
    }

    /// Overlay telemetry plus a redraw key that also covers host display changes.
    fn overlay_state(&self, prefs: ViewerPrefs) -> (String, String, DisplayTopology, Option<u32>) {
        let snapshot = self.shared.playback.snapshot();
        let telemetry = format_overlay_telemetry(&snapshot, prefs.codec);
        let active = self.effective_display(&snapshot.displays);
        let key = format!("{telemetry}\u{1}{:?}\u{1}{active:?}", snapshot.displays);
        (telemetry, key, snapshot.displays, active)
    }

    fn handle_overlay_hit(&self, hit: OverlayHit) {
        let video = self.video_hwnd.get();
        if video.is_null() {
            return;
        }
        self.release(Boundary::LocalControl);
        let prefs = self.current_prefs();
        if let Some(patch) = overlay_hit_patch(prefs, hit) {
            let hide_floating = {
                let mut slot = self.shared.lock_state();
                patch.apply(&mut slot.prefs);
                slot.prefs.hide_floating_button
            };
            self.overlay
                .borrow_mut()
                .set_hide_floating_button(hide_floating);
            self.emit_signal(WindowSignal::UpdatePrefs(patch));
            self.sync_immersive();
            self.sync_overlay(video, true);
            return;
        }
        match apply_overlay_hit(prefs, hit) {
            OverlayAction::ToggleBar => {
                self.escape_immersive();
                self.overlay.borrow_mut().toggle_expanded();
                self.overlay_hovered.set(None);
                self.overlay_pressed.set(None);
                self.sync_immersive();
                self.sync_overlay(video, true);
                self.sync_escape_bar_cursor(video);
            }
            OverlayAction::UpdatePrefs(_) => {}
            OverlayAction::ToggleFullscreen => {
                let enabled = !self.input.borrow().fullscreen();
                self.input.borrow_mut().set_fullscreen(enabled);
                self.set_fullscreen(video, enabled);
            }
            OverlayAction::SelectDisplay(id) => self.select_display(video, id),
            OverlayAction::SendCtrlAltDel => {
                self.emit_signal(WindowSignal::SendCtrlAltDel);
            }
            OverlayAction::Disconnect => {
                self.handle_disconnect(video);
            }
        }
    }

    fn hide_overlay(&self) {
        let overlay = self.overlay_hwnd.get();
        if !overlay.is_null() && self.overlay_visible.replace(false) {
            unsafe {
                ShowWindow(overlay, SW_HIDE);
            }
        }
        *self.overlay_layout.borrow_mut() = None;
        self.overlay_hovered.set(None);
        self.overlay_pressed.set(None);
    }

    fn sync_overlay(&self, video: HWND, force_redraw: bool) {
        let overlay = self.overlay_hwnd.get();
        if overlay.is_null() || !self.show_overlay {
            self.hide_overlay();
            return;
        }
        let visible = unsafe { IsWindowVisible(video) != 0 };
        let minimized = unsafe { IsIconic(video) != 0 };
        let prefs = self.current_prefs();
        let display = {
            let mut st = self.overlay.borrow_mut();
            st.set_hide_floating_button(prefs.hide_floating_button);
            st.set_owner_visibility(visible, minimized);
            st.display()
        };
        if display != OverlayDisplay::ExpandedBar {
            let was_open = self.cursor.borrow().escape_bar_open;
            self.cursor.borrow_mut().set_escape_bar_open(false);
            if was_open {
                // The bar closed (e.g. minimized): the synced cursor returns now.
                self.refresh_cursor(video);
            }
        }
        if display == OverlayDisplay::Hidden {
            self.hide_overlay();
            return;
        }
        let mut client = RECT::default();
        if unsafe { GetClientRect(video, &mut client) } == 0 {
            self.hide_overlay();
            return;
        }
        let client_w = client.right - client.left;
        let client_h = client.bottom - client.top;
        if client_w <= 0 || client_h <= 0 {
            self.hide_overlay();
            return;
        }
        let mut origin = POINT { x: 0, y: 0 };
        if unsafe { ClientToScreen(video, &mut origin) } == 0 {
            return;
        }
        let dpi = unsafe { GetDpiForWindow(video) };
        let dpi = if dpi == 0 { 96 } else { dpi };
        let (telemetry, key, topology, active_display) = if display == OverlayDisplay::ExpandedBar {
            self.overlay_state(prefs)
        } else {
            (
                String::new(),
                String::new(),
                DisplayTopology::default(),
                None,
            )
        };
        if !force_redraw
            && self.overlay_visible.get()
            && ((display == OverlayDisplay::ExpandedBar
                && *self.overlay_last_telemetry.borrow() == key)
                || display == OverlayDisplay::FloatingPill)
        {
            let cached = self
                .overlay_layout
                .borrow()
                .as_ref()
                .filter(|layout| layout.display == display)
                .map(|layout| (layout.offset_x, layout.offset_y));
            if let Some((offset_x, offset_y)) = cached {
                let dst_x = origin.x + offset_x;
                let dst_y = origin.y + offset_y;
                unsafe {
                    SetWindowPos(
                        overlay,
                        HWND_TOP,
                        dst_x,
                        dst_y,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                }
                return;
            }
        }

        let fullscreen = self.input.borrow().fullscreen();
        let Some(layout) = OverlayLayout::build(
            display,
            client_w,
            client_h,
            dpi,
            prefs,
            fullscreen,
            telemetry.clone(),
            &topology.displays,
            active_display,
        ) else {
            self.hide_overlay();
            return;
        };
        let dst_x = origin.x + layout.offset_x;
        let dst_y = origin.y + layout.offset_y;
        paint_overlay_layered(
            overlay,
            dst_x,
            dst_y,
            &layout,
            self.overlay_hovered.get(),
            self.overlay_pressed.get(),
            dpi,
        );
        *self.overlay_last_telemetry.borrow_mut() = key;
        *self.overlay_layout.borrow_mut() = Some(layout);
        if !self.overlay_visible.replace(true) {
            unsafe {
                ShowWindow(overlay, SW_SHOWNOACTIVATE);
            }
        }
        unsafe {
            SetWindowPos(
                overlay,
                HWND_TOP,
                dst_x,
                dst_y,
                0,
                0,
                SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }

    fn refresh_overlay_telemetry(&self, video: HWND) {
        if !self.overlay_visible.get() {
            return;
        }
        let prefs = self.current_prefs();
        if self.overlay.borrow().display() != OverlayDisplay::ExpandedBar {
            return;
        }
        let (_, key, _, _) = self.overlay_state(prefs);
        if *self.overlay_last_telemetry.borrow() != key {
            self.sync_overlay(video, true);
        }
    }
}

fn run_window(
    shared: Arc<Shared>,
    events: Sender<WindowSignal>,
    show_overlay: bool,
    title: Vec<u16>,
    waiting_title: Vec<u16>,
    started: mpsc::SyncSender<io::Result<()>>,
) -> io::Result<()> {
    let _dpi = match crate::windows_desktop_input::PhysicalPixels::enter() {
        Ok(dpi) => dpi,
        Err(error) => {
            let _ = started.send(Err(io::Error::other(error.to_string())));
            return Err(error);
        }
    };
    let initial_hide = shared.lock_state().prefs.hide_floating_button;
    let mut state = Box::new(WindowState {
        pointer_slot: RefCell::default(),
        shared,
        events,
        show_overlay,
        video_hwnd: Cell::new(null_mut()),
        overlay_hwnd: Cell::new(null_mut()),
        title,
        waiting_title,
        generation: Cell::new(0),
        stream_generation: Cell::new(0),
        tracking_mouse: Cell::new(false),
        overlay_tracking_mouse: Cell::new(false),
        input: RefCell::default(),
        overlay: RefCell::new(OverlayState::new(initial_hide)),
        overlay_layout: RefCell::new(None),
        overlay_hovered: Cell::new(None),
        overlay_pressed: Cell::new(None),
        overlay_visible: Cell::new(false),
        overlay_last_telemetry: RefCell::new(String::new()),
        pending_display: Cell::new(None),
        monitor_size: Cell::new(None),
        windowed: Cell::new(None),
        error: RefCell::new(None),
        arrow: Cell::new(null_mut()),
        cursor: RefCell::new(ViewerCursorState::new()),
        cursor_handle: RefCell::new(None),
        immersive: RefCell::new(ImmersiveKeyState::new()),
        immersive_escaped: Cell::new(false),
        immersive_pref_seen: Cell::new(false),
        ll_hook: Cell::new(null_mut()),
    });
    let instance = unsafe { GetModuleHandleW(null()) };
    let tid = unsafe { GetCurrentThreadId() };
    let video_class = wide(&format!("MioCubeStreamVideo-{tid}"));
    let overlay_class = wide(&format!("MioCubeStreamOverlay-{tid}"));
    let arrow = unsafe { LoadCursorW(null_mut(), IDC_ARROW) };
    state.arrow.set(arrow);

    let video_def = WNDCLASSW {
        style: 0,
        lpfnWndProc: Some(window_proc),
        hInstance: instance,
        hCursor: arrow,
        lpszClassName: video_class.as_ptr(),
        ..Default::default()
    };
    if unsafe { RegisterClassW(&video_def) } == 0 {
        let error = io::Error::last_os_error();
        let _ = started.send(Err(io::Error::other(error.to_string())));
        return Err(error);
    }

    let overlay_def = WNDCLASSW {
        style: 0,
        lpfnWndProc: Some(overlay_proc),
        hInstance: instance,
        hCursor: arrow,
        lpszClassName: overlay_class.as_ptr(),
        ..Default::default()
    };
    if unsafe { RegisterClassW(&overlay_def) } == 0 {
        let error = io::Error::last_os_error();
        unsafe {
            UnregisterClassW(video_class.as_ptr(), instance);
        }
        let _ = started.send(Err(io::Error::other(error.to_string())));
        return Err(error);
    }

    let state_ptr = (&mut *state as *mut WindowState).cast::<c_void>();
    // Main video window: NO WS_EX_LAYERED so DXGI Flip-Model can achieve Independent Flip.
    let window = unsafe {
        CreateWindowExW(
            0,
            video_class.as_ptr(),
            state.waiting_title.as_ptr(),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            DEFAULT_WINDOW_WIDTH,
            DEFAULT_WINDOW_HEIGHT,
            null_mut(),
            null_mut(),
            instance,
            state_ptr,
        )
    };
    if window.is_null() {
        let error = io::Error::last_os_error();
        unsafe {
            UnregisterClassW(overlay_class.as_ptr(), instance);
            UnregisterClassW(video_class.as_ptr(), instance);
        }
        let _ = started.send(Err(io::Error::other(error.to_string())));
        return Err(error);
    }
    state.video_hwnd.set(window);

    // Independent transparent Parsec-style floating overlay popup owned by `window`.
    let overlay = unsafe {
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            overlay_class.as_ptr(),
            null(),
            WS_POPUP,
            0,
            0,
            1,
            1,
            window,
            null_mut(),
            instance,
            state_ptr,
        )
    };
    if overlay.is_null() {
        let error = io::Error::last_os_error();
        unsafe {
            DestroyWindow(window);
            UnregisterClassW(overlay_class.as_ptr(), instance);
            UnregisterClassW(video_class.as_ptr(), instance);
        }
        let _ = started.send(Err(io::Error::other(error.to_string())));
        return Err(error);
    }
    state.overlay_hwnd.set(overlay);

    let result = if unsafe { SetTimer(window, 1, 250, None) } == 0 {
        let error = io::Error::last_os_error();
        let _ = started.send(Err(io::Error::other(error.to_string())));
        state.overlay_hwnd.set(null_mut());
        unsafe {
            DestroyWindow(overlay);
            DestroyWindow(window);
        }
        Err(error)
    } else {
        let mut rect = RECT::default();
        if unsafe { GetClientRect(window, &mut rect) } != 0 {
            let w = (rect.right - rect.left).max(1) as u32;
            let h = (rect.bottom - rect.top).max(1) as u32;
            state
                .shared
                .client_size
                .store(pack_size(w, h), Ordering::Release);
        }
        state.shared.lock_state().window = window as usize;
        unsafe {
            ShowWindow(window, SW_SHOW);
        }
        state.sync_overlay(window, true);
        let _ = started.send(Ok(()));

        let mut message = MSG::default();
        loop {
            let next = unsafe { GetMessageW(&mut message, null_mut(), 0, 0) };
            if next == -1 {
                state.fail(io::Error::last_os_error());
                unsafe {
                    DestroyWindow(window);
                }
                break;
            }
            if next == 0 {
                break;
            }
            // No TranslateMessage: physical HID key forwarding does not use IME text input.
            unsafe {
                DispatchMessageW(&message);
            }
        }
        state.error.borrow_mut().take().map_or(Ok(()), Err)
    };

    state.uninstall_hook();
    drop(state.cursor_handle.borrow_mut().take());
    unsafe {
        UnregisterClassW(overlay_class.as_ptr(), instance);
        UnregisterClassW(video_class.as_ptr(), instance);
    }
    result
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        window_proc_inner(window, message, wparam, lparam)
    }))
    .unwrap_or_else(|_| {
        let state = unsafe { GetWindowLongPtrW(window, GWLP_USERDATA) } as *const WindowState;
        let destroy_allowed = if !state.is_null() {
            let state = unsafe { &*state };
            state.shared.stop.cancel();
            state.shared.closed.cancel();
            state.shared.destroy_allowed.load(Ordering::Acquire)
        } else {
            true
        };
        if message == WM_CLOSE && !destroy_allowed {
            return 0;
        }
        unsafe { DefWindowProcW(window, message, wparam, lparam) }
    })
}

unsafe fn window_proc_inner(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if message == WM_NCCREATE {
        let create = unsafe { &*(lparam as *const CREATESTRUCTW) };
        unsafe {
            SetWindowLongPtrW(window, GWLP_USERDATA, create.lpCreateParams as isize);
        }
    }
    let state = unsafe { GetWindowLongPtrW(window, GWLP_USERDATA) } as *const WindowState;
    if state.is_null() {
        return unsafe { DefWindowProcW(window, message, wparam, lparam) };
    }
    let state = unsafe { &*state };

    // Local hotkeys always execute locally and never leak to the remote host.
    if matches!(message, WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP) {
        let key = match wparam as u16 {
            VK_OEM_3 => Some(LocalKey::Grave),
            VK_F11 => Some(LocalKey::Fullscreen),
            0x44 => Some(LocalKey::Display),
            _ => None,
        };
        if let Some(key) = key {
            let down = matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN);
            let repeat = lparam & (1 << 30) != 0;
            let ctrl_alt =
                unsafe { GetKeyState(VK_CONTROL as i32) < 0 && GetKeyState(VK_MENU as i32) < 0 };
            let ctrl_shift = unsafe {
                GetKeyState(VK_CONTROL as i32) < 0
                    && GetKeyState(VK_SHIFT as i32) < 0
                    && GetKeyState(VK_MENU as i32) >= 0
            };
            let action = state
                .input
                .borrow_mut()
                .local_key(key, down, repeat, ctrl_alt, ctrl_shift);
            if let Some(action) = action {
                state.local_action(window, action);
                return 0;
            }
        }
    }

    match message {
        WM_TIMER => {
            if state.shared.destroy_allowed.load(Ordering::Acquire) {
                unsafe {
                    DestroyWindow(window);
                }
            } else if !state.shared.stop.is_cancelled() {
                state.refresh_overlay_telemetry(window);
            }
            return 0;
        }
        WM_STREAM_HIDE => {
            state.hide_for_teardown(window);
            return 0;
        }
        WM_STREAM_SYNC => {
            let generation = state.shared.lock_state().generation;
            if state.generation.get() != generation {
                state.release(Boundary::StreamEnded);
                state.generation.set(generation);
                unsafe {
                    SetWindowTextW(window, state.waiting_title.as_ptr());
                }
            }
            state.sync_cursor(window);
            state.sync_immersive();
            state.sync_overlay(window, true);
            return 0;
        }
        WM_STREAM_CURSOR => {
            state.sync_cursor(window);
            return 0;
        }
        WM_STREAM_IMMERSIVE_ESCAPE => {
            // Same path as the plain-window `Ctrl+Alt+~`: release everything,
            // leave Immersive and toggle the bar. Key-up stays local too.
            let action =
                state
                    .input
                    .borrow_mut()
                    .local_key(LocalKey::Grave, true, false, true, false);
            if let Some(action) = action {
                state.local_action(window, action);
            }
            return 0;
        }
        WM_SETCURSOR if (lparam & 0xffff) as u32 == HTCLIENT => {
            // Synced remote cursor at zero latency: set from the cached
            // handle, never rescaled and never warping the local pointer.
            let effective = state.effective_cursor(window);
            state.set_effective_cursor(effective);
            return 1;
        }
        WM_SETFOCUS => {
            state.set_window_focus(window, true);
            state.emit_signal(WindowSignal::Focus(true));
            return 0;
        }
        WM_STREAM_TITLE_LIVE => {
            unsafe {
                SetWindowTextW(window, state.title.as_ptr());
            }
            state.refresh_overlay_telemetry(window);
            state.sync_escape_bar_cursor(window);
            return 0;
        }
        WM_ERASEBKGND => return 1,
        WM_PAINT => {
            // D3D11 Flip-Model swap chain owns the entire client surface.
            let mut paint = PAINTSTRUCT::default();
            unsafe {
                BeginPaint(window, &mut paint);
                EndPaint(window, &paint);
            }
            return 0;
        }
        WM_SIZE => {
            let minimized = unsafe { IsIconic(window) != 0 };
            let changed = {
                let mut slot = state.shared.lock_state();
                std::mem::replace(&mut slot.minimized, minimized) != minimized
            };
            if changed {
                if minimized {
                    state.release(Boundary::FocusLost);
                }
                state.emit_signal(WindowSignal::Visibility(!minimized));
            }
            let width = (lparam & 0xffff) as u32;
            let height = ((lparam >> 16) & 0xffff) as u32;
            if width > 0 && height > 0 {
                state
                    .shared
                    .client_size
                    .store(pack_size(width, height), Ordering::Release);
                state.emit_signal(WindowSignal::Resized { width, height });
            }
            state.sync_overlay(window, false);
            return 0;
        }
        WM_MOVE | WM_WINDOWPOSCHANGED | WM_SHOWWINDOW | WM_DISPLAYCHANGE => {
            state.sync_overlay(window, false);
            state.report_monitor(window);
        }
        WM_DPICHANGED => {
            // SetWindowPos generates WM_SIZE with the new physical client size.
            let suggested = unsafe { &*(lparam as *const RECT) };
            unsafe {
                SetWindowPos(
                    window,
                    null_mut(),
                    suggested.left,
                    suggested.top,
                    suggested.right - suggested.left,
                    suggested.bottom - suggested.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            state.sync_overlay(window, true);
            return 0;
        }
        WM_KILLFOCUS | WM_CANCELMODE | WM_ENTERMENULOOP | WM_ENTERSIZEMOVE | WM_CAPTURECHANGED => {
            state.release(if message == WM_KILLFOCUS {
                Boundary::FocusLost
            } else {
                Boundary::Cancelled
            });
            if message == WM_KILLFOCUS {
                // Hook off and local arrow back before another window gets keys.
                state.set_window_focus(window, false);
                state.emit_signal(WindowSignal::Focus(false));
            }
            return 0;
        }
        WM_MOUSEMOVE => {
            if !state.tracking_mouse.get() {
                let mut tracking = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: window,
                    dwHoverTime: 0,
                };
                state
                    .tracking_mouse
                    .set(unsafe { TrackMouseEvent(&mut tracking) } != 0);
            }
            state.pointer(window, client_point(lparam));
            return 0;
        }
        WM_MOUSELEAVE => {
            state.tracking_mouse.set(false);
            state.release(Boundary::PointerLeft);
            state.refresh_cursor(window);
            return 0;
        }
        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_MBUTTONDOWN | WM_MBUTTONUP | WM_RBUTTONDOWN
        | WM_RBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP => {
            let down = matches!(
                message,
                WM_LBUTTONDOWN | WM_MBUTTONDOWN | WM_RBUTTONDOWN | WM_XBUTTONDOWN
            );
            let point = client_point(lparam);
            let button = match message {
                WM_LBUTTONDOWN | WM_LBUTTONUP => MouseButton::Left,
                WM_MBUTTONDOWN | WM_MBUTTONUP => MouseButton::Middle,
                WM_XBUTTONDOWN | WM_XBUTTONUP => {
                    if wparam >> 16 == 1 {
                        MouseButton::X1
                    } else {
                        MouseButton::X2
                    }
                }
                _ => MouseButton::Right,
            };
            if down {
                if state.pointer(window, point)
                    && let Some(event) = state.input.borrow_mut().button(button, true)
                {
                    state.emit_input(event);
                }
            } else if state.input.borrow().button_held(button) {
                let _ = state.pointer(window, point);
                if let Some(event) = state.input.borrow_mut().button(button, false) {
                    state.emit_input(event);
                }
            }
            return if matches!(message, WM_XBUTTONDOWN | WM_XBUTTONUP) {
                1
            } else {
                0
            };
        }
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            let mut point = client_point(lparam);
            if unsafe { ScreenToClient(window, &mut point) } != 0 && state.pointer(window, point) {
                let units = (wparam >> 16) as u16 as i16;
                state.emit_input(if message == WM_MOUSEHWHEEL {
                    ViewerEvent::wheel_units(units, 0)
                } else {
                    ViewerEvent::wheel_units(0, units)
                });
            }
            return 0;
        }
        WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP => {
            let down = matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN);
            if (!down || state.pointer_over_viewport(window))
                && let Some(usage) = key_usage(wparam, lparam)
            {
                let repeat = lparam & (1 << 30) != 0;
                if wparam == VK_PAUSE as usize {
                    if down && !repeat {
                        state.emit_input(ViewerEvent::Key { usage, down: true });
                        state.emit_input(ViewerEvent::Key { usage, down: false });
                    }
                } else if let Some(event) = state.input.borrow_mut().key(usage, down, repeat) {
                    state.emit_input(event);
                }
            }
            return 0;
        }
        WM_CLOSE => {
            state.handle_close(window);
            return 0;
        }
        WM_DESTROY => {
            state.shared.stop.cancel();
            state.cursor.borrow_mut().set_window_focused(false);
            state.immersive_escaped.set(true);
            state.sync_immersive();
            let overlay = state.overlay_hwnd.replace(null_mut());
            if !overlay.is_null() {
                unsafe {
                    DestroyWindow(overlay);
                }
            }
            {
                let mut slot = state.shared.lock_state();
                slot.window = 0;
                slot.live = false;
                slot.shown = None;
            }
            state.release(Boundary::StreamEnded);
            unsafe {
                KillTimer(window, 1);
                PostQuitMessage(0);
            }
            return 0;
        }
        WM_NCDESTROY => unsafe {
            SetWindowLongPtrW(window, GWLP_USERDATA, 0);
        },
        _ => {}
    }
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

/// `WH_KEYBOARD_LL` callback. Runs on the viewer thread (it is the installing
/// thread) and never lets a panic unwind into Windows.
unsafe extern "system" fn ll_keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let consumed = std::panic::catch_unwind(|| unsafe { ll_keyboard_event(code, wparam, lparam) })
        .unwrap_or(false);
    if consumed {
        1
    } else {
        unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) }
    }
}

/// Returns `true` when the event was consumed locally.
///
/// # Safety
/// `lparam` must point at a `KBDLLHOOKSTRUCT` when `code == HC_ACTION`, as
/// Windows guarantees for `WH_KEYBOARD_LL`.
unsafe fn ll_keyboard_event(code: i32, wparam: WPARAM, lparam: LPARAM) -> bool {
    if code != HC_ACTION || lparam == 0 {
        return false;
    }
    let event = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
    // Replayed input (ours or another tool's) is never intercepted.
    if event.flags & LLKHF_INJECTED != 0 {
        return false;
    }
    let down = match wparam as u32 {
        WM_KEYDOWN | WM_SYSKEYDOWN => true,
        WM_KEYUP | WM_SYSKEYUP => false,
        _ => return false,
    };
    let state = HOOK_STATE.with(Cell::get);
    if state.is_null() {
        return false;
    }
    let state = unsafe { &*state };
    let extended = event.flags & LLKHF_EXTENDED != 0;
    let decision = {
        // A nested callback while the state is borrowed must not panic.
        let Ok(mut immersive) = state.immersive.try_borrow_mut() else {
            return false;
        };
        decide_ll_keyboard_event(&mut immersive, event.vkCode, event.scanCode, extended, down)
    };
    match decision {
        LlKeyDecision::PassThrough => false,
        LlKeyDecision::Swallow => true,
        LlKeyDecision::InterceptForward => {
            state.forward_intercepted_key(event.scanCode, extended, down);
            true
        }
        LlKeyDecision::EscapeTriggered => {
            let video = state.video_hwnd.get();
            if !video.is_null() {
                unsafe {
                    PostMessageW(video, WM_STREAM_IMMERSIVE_ESCAPE, 0, 0);
                }
            }
            true
        }
    }
}

unsafe extern "system" fn overlay_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        overlay_proc_inner(window, message, wparam, lparam)
    }))
    .unwrap_or_else(|_| unsafe { DefWindowProcW(window, message, wparam, lparam) })
}

unsafe fn overlay_proc_inner(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_NCCREATE {
        let create = unsafe { &*(lparam as *const CREATESTRUCTW) };
        unsafe {
            SetWindowLongPtrW(window, GWLP_USERDATA, create.lpCreateParams as isize);
        }
    }
    let state = unsafe { GetWindowLongPtrW(window, GWLP_USERDATA) } as *const WindowState;
    if state.is_null() {
        return unsafe { DefWindowProcW(window, message, wparam, lparam) };
    }
    let state = unsafe { &*state };

    match message {
        WM_MOUSEACTIVATE => return MA_NOACTIVATE as LRESULT,
        WM_ERASEBKGND => return 1,
        WM_SETCURSOR if (lparam & 0xffff) as u32 == HTCLIENT => {
            unsafe {
                SetCursor(state.arrow.get());
            }
            return 1;
        }
        WM_MOUSEMOVE => {
            if !state.overlay_tracking_mouse.get() {
                let mut tracking = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: window,
                    dwHoverTime: 0,
                };
                state
                    .overlay_tracking_mouse
                    .set(unsafe { TrackMouseEvent(&mut tracking) } != 0);
            }
            let point = client_point(lparam);
            let hovered = state
                .overlay_layout
                .borrow()
                .as_ref()
                .and_then(|layout| layout.hit_test(point.x, point.y));
            if state.overlay_hovered.replace(hovered) != hovered {
                let video = state.video_hwnd.get();
                if !video.is_null() {
                    state.sync_overlay(video, true);
                }
            }
            let video = state.video_hwnd.get();
            if !video.is_null() {
                // Pointer over the control bar: local cursor, immediately.
                state.refresh_cursor(video);
            }
            return 0;
        }
        WM_MOUSELEAVE => {
            state.overlay_tracking_mouse.set(false);
            let changed =
                state.overlay_hovered.take().is_some() || state.overlay_pressed.take().is_some();
            let video = state.video_hwnd.get();
            if changed && !video.is_null() {
                state.sync_overlay(video, true);
            }
            if !video.is_null() {
                state.refresh_cursor(video);
            }
            return 0;
        }
        WM_LBUTTONDOWN => {
            let point = client_point(lparam);
            let hit = state
                .overlay_layout
                .borrow()
                .as_ref()
                .and_then(|layout| layout.hit_test(point.x, point.y));
            state.overlay_pressed.set(hit);
            let video = state.video_hwnd.get();
            if !video.is_null() {
                state.sync_overlay(video, true);
            }
            return 0;
        }
        WM_LBUTTONUP => {
            let point = client_point(lparam);
            let hit = state
                .overlay_layout
                .borrow()
                .as_ref()
                .and_then(|layout| layout.hit_test(point.x, point.y));
            let pressed = state.overlay_pressed.take();
            if let (Some(pressed), Some(hit)) = (pressed, hit)
                && pressed == hit
            {
                state.handle_overlay_hit(hit);
            } else {
                let video = state.video_hwnd.get();
                if !video.is_null() {
                    state.sync_overlay(video, true);
                }
            }
            return 0;
        }
        WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN | WM_MBUTTONUP | WM_MOUSEWHEEL => {
            // Swallow all pointer clicks/scrolls over the overlay so nothing leaks to remote.
            return 0;
        }
        WM_NCDESTROY => unsafe {
            SetWindowLongPtrW(window, GWLP_USERDATA, 0);
        },
        _ => {}
    }
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

// ---------------------------------------------------------------------------
// Premultiplied 32-bit ARGB rendering for UpdateLayeredWindow
// ---------------------------------------------------------------------------

struct DibSurface {
    dc: HDC,
    bitmap: HBITMAP,
    old_bitmap: *mut c_void,
    bits: *mut u32,
    width: i32,
    height: i32,
    pixel_count: usize,
}

impl DibSurface {
    fn new(width: i32, height: i32) -> Option<Self> {
        let w = usize::try_from(width).ok().filter(|&v| v > 0)?;
        let h = usize::try_from(height).ok().filter(|&v| v > 0)?;
        let pixel_count = w.checked_mul(h)?;
        // Also ensure 4-byte pixel buffer size fits in isize for slice construction.
        let byte_len = pixel_count.checked_mul(size_of::<u32>())?;
        if byte_len > isize::MAX as usize {
            return None;
        }
        let dc = unsafe { CreateCompatibleDC(null_mut()) };
        if dc.is_null() {
            return None;
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height, // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = null_mut();
        let bitmap =
            unsafe { CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0) };
        if bitmap.is_null() || bits.is_null() {
            unsafe {
                if !bitmap.is_null() {
                    DeleteObject(bitmap);
                }
                DeleteDC(dc);
            }
            return None;
        }
        let old_bitmap = unsafe { SelectObject(dc, bitmap) };
        if old_bitmap.is_null() {
            unsafe {
                DeleteObject(bitmap);
                DeleteDC(dc);
            }
            return None;
        }
        let mut surface = Self {
            dc,
            bitmap,
            old_bitmap,
            bits: bits.cast::<u32>(),
            width,
            height,
            pixel_count,
        };
        surface.pixels_mut().fill(0);
        Some(surface)
    }

    fn pixels_mut(&mut self) -> &mut [u32] {
        unsafe { slice::from_raw_parts_mut(self.bits, self.pixel_count) }
    }

    fn pixels(&self) -> &[u32] {
        unsafe { slice::from_raw_parts(self.bits, self.pixel_count) }
    }
}

impl Drop for DibSurface {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old_bitmap);
            DeleteObject(self.bitmap);
            DeleteDC(self.dc);
        }
    }
}

#[inline]
fn blend_over(dst: u32, r: u8, g: u8, b: u8, a: u8) -> u32 {
    if a == 0 {
        return dst;
    }
    let a_u = a as u32;
    let sr = (r as u32 * a_u + 127) / 255;
    let sg = (g as u32 * a_u + 127) / 255;
    let sb = (b as u32 * a_u + 127) / 255;
    if a == 255 {
        return (255u32 << 24) | (sr << 16) | (sg << 8) | sb;
    }
    let inv = 255 - a_u;
    let da = (dst >> 24) & 0xff;
    let dr = (dst >> 16) & 0xff;
    let dg = (dst >> 8) & 0xff;
    let db = dst & 0xff;
    let oa = (a_u + (da * inv + 127) / 255).min(255);
    let or = (sr + (dr * inv + 127) / 255).min(255);
    let og = (sg + (dg * inv + 127) / 255).min(255);
    let ob = (sb + (db * inv + 127) / 255).min(255);
    (oa << 24) | (or << 16) | (og << 8) | ob
}

fn fill_rounded_rect(
    pixels: &mut [u32],
    stride: i32,
    height: i32,
    rect: PixelRect,
    radius: f32,
    fill: (u8, u8, u8, u8),
    border: (u8, u8, u8, u8),
) {
    let x0 = rect.left.max(0);
    let y0 = rect.top.max(0);
    let x1 = rect.right.min(stride);
    let y1 = rect.bottom.min(height);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let half_w = rect.width() as f32 * 0.5;
    let half_h = rect.height() as f32 * 0.5;
    let cx = rect.left as f32 + half_w;
    let cy = rect.top as f32 + half_h;
    let r = radius.min(half_w).min(half_h).max(0.0);
    let bx = half_w - r;
    let by = half_h - r;

    for y in y0..y1 {
        let py = (y as f32 + 0.5 - cy).abs() - by;
        let row = (y * stride) as usize;
        for x in x0..x1 {
            let px = (x as f32 + 0.5 - cx).abs() - bx;
            let ox = px.max(0.0);
            let oy = py.max(0.0);
            let dist = (ox * ox + oy * oy).sqrt() + px.max(py).min(0.0) - r;
            if dist >= 0.75 {
                continue;
            }
            let outer_cov = (0.75 - dist).clamp(0.0, 1.0);
            let idx = row + x as usize;
            let fill_a = ((fill.3 as f32) * outer_cov).round() as u8;
            let mut px_val = blend_over(pixels[idx], fill.0, fill.1, fill.2, fill_a);
            if border.3 > 0 && dist > -1.25 {
                let inner_cov = (dist + 1.25).clamp(0.0, 1.0);
                let border_cov = outer_cov.min(inner_cov);
                let border_a = ((border.3 as f32) * border_cov).round() as u8;
                px_val = blend_over(px_val, border.0, border.1, border.2, border_a);
            }
            pixels[idx] = px_val;
        }
    }
}

fn fill_circle(
    pixels: &mut [u32],
    stride: i32,
    height: i32,
    cx: f32,
    cy: f32,
    radius: f32,
    color: (u8, u8, u8, u8),
) {
    let x0 = (cx - radius - 1.0).floor().max(0.0) as i32;
    let y0 = (cy - radius - 1.0).floor().max(0.0) as i32;
    let x1 = (cx + radius + 1.0).ceil().min(stride as f32) as i32;
    let y1 = (cy + radius + 1.0).ceil().min(height as f32) as i32;
    for y in y0..y1 {
        let dy = y as f32 + 0.5 - cy;
        let row = (y * stride) as usize;
        for x in x0..x1 {
            let dx = x as f32 + 0.5 - cx;
            let dist = (dx * dx + dy * dy).sqrt() - radius;
            if dist >= 0.75 {
                continue;
            }
            let cov = (0.75 - dist).clamp(0.0, 1.0);
            let a = ((color.3 as f32) * cov).round() as u8;
            let idx = row + x as usize;
            pixels[idx] = blend_over(pixels[idx], color.0, color.1, color.2, a);
        }
    }
}

fn composite_text_mask(canvas: &mut [u32], mask: &[u32], r: u8, g: u8, b: u8, max_alpha: u8) {
    for (dst, &src) in canvas.iter_mut().zip(mask.iter()) {
        // White antialiased GDI text on black background stores coverage in RGB channels.
        let lum = (src >> 8) & 0xff;
        if lum != 0 {
            let a = ((lum * max_alpha as u32 + 127) / 255) as u8;
            *dst = blend_over(*dst, r, g, b, a);
        }
    }
}

fn create_ui_font(height_px: i32, medium: bool) -> HFONT {
    let face = wide("Microsoft YaHei UI");
    unsafe {
        CreateFontW(
            -height_px,
            0,
            0,
            0,
            if medium {
                FW_MEDIUM as i32
            } else {
                FW_NORMAL as i32
            },
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            ANTIALIASED_QUALITY as u32,
            DEFAULT_PITCH as u32,
            face.as_ptr(),
        )
    }
}

fn draw_text_line(dc: HDC, rect: PixelRect, text: &str, flags: u32) {
    let wide_text: Vec<u16> = text.encode_utf16().collect();
    if wide_text.is_empty() {
        return;
    }
    let mut r = RECT {
        left: rect.left,
        top: rect.top,
        right: rect.right,
        bottom: rect.bottom,
    };
    unsafe {
        DrawTextW(
            dc,
            wide_text.as_ptr(),
            wide_text.len() as i32,
            &mut r,
            flags,
        );
    }
}

fn paint_overlay_layered(
    overlay: HWND,
    dst_x: i32,
    dst_y: i32,
    layout: &OverlayLayout,
    hovered: Option<OverlayHit>,
    pressed: Option<OverlayHit>,
    dpi: u32,
) {
    let Some(mut canvas) = DibSurface::new(layout.width, layout.height) else {
        return;
    };
    let Some(mut mask) = DibSurface::new(layout.width, layout.height) else {
        return;
    };
    let scale = (dpi.max(96) as f32) / 96.0;
    let pixels = canvas.pixels_mut();

    // Panel background
    match layout.display {
        OverlayDisplay::FloatingPill => {
            if let Some(button) = layout.buttons.first() {
                let is_pressed = pressed == Some(button.hit);
                let is_hovered = hovered == Some(button.hit);
                let fill = if is_pressed {
                    (40, 62, 92, 240)
                } else if is_hovered {
                    (28, 44, 68, 232)
                } else {
                    (16, 23, 35, 212)
                };
                let border = if is_hovered {
                    (120, 198, 255, 165)
                } else {
                    (110, 180, 245, 96)
                };
                fill_rounded_rect(
                    pixels,
                    layout.width,
                    layout.height,
                    button.rect,
                    (button.rect.height() as f32) * 0.5,
                    fill,
                    border,
                );
                // Glowing cyan indicator dot on the left of the Parsec pill.
                let dot_x = button.rect.left as f32 + 12.0 * scale;
                let dot_y = (button.rect.top + button.rect.bottom) as f32 * 0.5;
                fill_circle(
                    pixels,
                    layout.width,
                    layout.height,
                    dot_x,
                    dot_y,
                    3.6 * scale,
                    (74, 222, 186, 245),
                );
            }
        }
        OverlayDisplay::ExpandedBar => {
            let panel = PixelRect {
                left: 0,
                top: 0,
                right: layout.width,
                bottom: layout.height,
            };
            fill_rounded_rect(
                pixels,
                layout.width,
                layout.height,
                panel,
                10.0 * scale,
                (14, 18, 26, 222),
                (255, 255, 255, 44),
            );
            for button in &layout.buttons {
                let is_pressed = pressed == Some(button.hit);
                let is_hovered = hovered == Some(button.hit);
                let (fill, border) = match button.tone {
                    ButtonTone::Selected => (
                        if is_pressed {
                            (34, 108, 214, 245)
                        } else if is_hovered {
                            (58, 140, 248, 245)
                        } else {
                            (42, 122, 232, 232)
                        },
                        (148, 202, 255, 165),
                    ),
                    ButtonTone::Danger => (
                        if is_pressed {
                            (168, 38, 48, 245)
                        } else if is_hovered {
                            (218, 60, 72, 242)
                        } else {
                            (192, 46, 58, 218)
                        },
                        (255, 148, 156, 130),
                    ),
                    ButtonTone::Pill | ButtonTone::Normal => (
                        if is_pressed {
                            (255, 255, 255, 58)
                        } else if is_hovered {
                            (255, 255, 255, 42)
                        } else {
                            (255, 255, 255, 20)
                        },
                        (255, 255, 255, if is_hovered { 74 } else { 32 }),
                    ),
                };
                fill_rounded_rect(
                    pixels,
                    layout.width,
                    layout.height,
                    button.rect,
                    6.0 * scale,
                    fill,
                    border,
                );
            }
        }
        OverlayDisplay::Hidden => return,
    }

    // Text pass 1: crisp white button labels
    let btn_font = create_ui_font((12.5 * scale).round() as i32, true);
    let label_font = create_ui_font((11.5 * scale).round() as i32, false);
    unsafe {
        SetBkMode(mask.dc, TRANSPARENT as i32);
        SetTextColor(mask.dc, 0x00FF_FFFF);
    }
    let mut old_font = if !btn_font.is_null() {
        unsafe { SelectObject(mask.dc, btn_font) }
    } else {
        null_mut()
    };
    for button in &layout.buttons {
        let mut text_rect = button.rect;
        if layout.display == OverlayDisplay::FloatingPill {
            text_rect.left += (14.0 * scale).round() as i32;
        }
        draw_text_line(
            mask.dc,
            text_rect,
            &button.label,
            DT_SINGLELINE | DT_VCENTER | DT_CENTER | DT_NOPREFIX,
        );
    }
    unsafe {
        GdiFlush();
    }
    composite_text_mask(pixels, mask.pixels(), 246, 249, 255, 255);

    // Text pass 2: muted group captions and telemetry line
    if layout.display == OverlayDisplay::ExpandedBar {
        mask.pixels_mut().fill(0);
        if !label_font.is_null() {
            let prev = unsafe { SelectObject(mask.dc, label_font) };
            if old_font.is_null() {
                old_font = prev;
            }
        }
        for label in &layout.labels {
            draw_text_line(
                mask.dc,
                label.rect,
                &label.text,
                DT_SINGLELINE | DT_VCENTER | DT_LEFT | DT_NOPREFIX,
            );
        }
        if let Some(telemetry_rect) = layout.telemetry_rect
            && !layout.telemetry_text.is_empty()
            && telemetry_rect.width() > 0
        {
            draw_text_line(
                mask.dc,
                telemetry_rect,
                &layout.telemetry_text,
                DT_SINGLELINE | DT_VCENTER | DT_LEFT | DT_END_ELLIPSIS | DT_NOPREFIX,
            );
        }
        unsafe {
            GdiFlush();
        }
        composite_text_mask(pixels, mask.pixels(), 184, 198, 218, 236);
    }

    if !old_font.is_null() {
        unsafe {
            SelectObject(mask.dc, old_font);
        }
    }
    if !btn_font.is_null() {
        unsafe {
            DeleteObject(btn_font);
        }
    }
    if !label_font.is_null() {
        unsafe {
            DeleteObject(label_font);
        }
    }

    let screen_dc = unsafe { GetDC(null_mut()) };
    if screen_dc.is_null() {
        return;
    }
    let pt_dst = POINT { x: dst_x, y: dst_y };
    let pt_src = POINT { x: 0, y: 0 };
    let size = SIZE {
        cx: layout.width,
        cy: layout.height,
    };
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: 255,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };
    unsafe {
        UpdateLayeredWindow(
            overlay, screen_dc, &pt_dst, &size, canvas.dc, &pt_src, 0, &blend, ULW_ALPHA,
        );
        ReleaseDC(null_mut(), screen_dc);
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

fn client_point(lparam: LPARAM) -> POINT {
    POINT {
        x: lparam as u16 as i16 as i32,
        y: (lparam >> 16) as u16 as i16 as i32,
    }
}

fn key_usage(virtual_key: WPARAM, data: LPARAM) -> Option<u16> {
    let scan = if virtual_key == VK_PAUSE as usize {
        ScanCode::PAUSE
    } else if virtual_key == VK_SNAPSHOT as usize {
        ScanCode::PRINT_SCREEN
    } else {
        ScanCode::from_set1(((data >> 16) & 0x7f) as u16, data & (1 << 24) != 0)
    };
    keyboard_page_usage(scan)
}

// Stream control carries only a keyboard/keypad usage, without a page field.
fn keyboard_page_usage(scan: ScanCode) -> Option<u16> {
    let key = scan.physical_key()?;
    (key.page == 7).then_some(key.usage)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_coordinates_include_both_edges_and_clamp_dragging() {
        let rect = letterbox_rect(1000, 1000, 1920, 1080);
        assert_eq!(
            (rect.left, rect.top, rect.right, rect.bottom),
            (0, 219, 1000, 781)
        );
        assert_eq!(normalize_video_point(0, 219, rect), Some((0, 0)));
        assert_eq!(normalize_video_point(999, 780, rect), Some((65535, 65535)));
        assert_eq!(normalize_video_point(-100, -100, rect), Some((0, 0)));
        assert_eq!(
            normalize_video_point(1100, 1100, rect),
            Some((65535, 65535))
        );
        assert_eq!(
            normalize_video_point(0, 0, PixelRect::new(0, 0, 0, 1000)),
            None
        );
    }

    #[test]
    fn physical_keys_distinguish_extended_keys() {
        assert_eq!(key_usage(0, 0x1d << 16), Some(0xe0));
        assert_eq!(key_usage(0, (0x1d << 16) | (1 << 24)), Some(0xe4));
        assert_eq!(key_usage(0, 0x1e << 16), Some(0x04));
        assert_eq!(key_usage(0, (0x1c << 16) | (1 << 24)), Some(0x58));
        assert_eq!(key_usage(VK_PAUSE as usize, 0), Some(0x48));
        assert_eq!(key_usage(VK_SNAPSHOT as usize, 0), Some(0x46));
        assert_eq!(key_usage(0, 0), None);
    }

    #[test]
    fn window_accepts_both_numlock_forms_and_rejects_consumer_usages() {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_NUMLOCK;

        assert_eq!(key_usage(VK_NUMLOCK as usize, 0x45 << 16), Some(0x53));
        assert_eq!(key_usage(VK_NUMLOCK as usize, 0x145 << 16), Some(0x53));
        // Consumer Mute (0x0c:e2) must not become keyboard Left Alt (7:e2).
        assert_eq!(key_usage(0, 0x120 << 16), None);
    }

    #[test]
    fn bgra_boundary_checks_stride_and_total_bytes() {
        let mut frame = BgraFrame {
            sequence: 1,
            width: 3,
            height: 2,
            stride: 16,
            pixels: vec![0; 32],
        };
        assert!(frame.validate().is_ok());
        frame.stride = 11;
        assert!(frame.validate().is_err());
        frame.stride = 16;
        frame.pixels.pop();
        assert!(frame.validate().is_err());
    }

    #[test]
    fn window_input_queue_overflow_stops_window() {
        let (events, _receiver) = channel(4);
        let state = WindowState {
            pointer_slot: RefCell::default(),
            shared: Arc::new(Shared {
                state: Mutex::new(PresentationSlot::default()),
                client_size: AtomicU64::new(pack_size(1280, 760)),
                stop: CancellationToken::new(),
                closed: CancellationToken::new(),
                destroy_allowed: AtomicBool::new(false),
                playback: PlaybackStatus::default(),
            }),
            events,
            show_overlay: false,
            video_hwnd: Cell::new(null_mut()),
            overlay_hwnd: Cell::new(null_mut()),
            title: Vec::new(),
            waiting_title: Vec::new(),
            generation: Cell::new(3),
            stream_generation: Cell::new(1),
            tracking_mouse: Cell::new(false),
            overlay_tracking_mouse: Cell::new(false),
            input: RefCell::default(),
            overlay: RefCell::new(OverlayState::new(false)),
            overlay_layout: RefCell::new(None),
            overlay_hovered: Cell::new(None),
            overlay_pressed: Cell::new(None),
            overlay_visible: Cell::new(false),
            overlay_last_telemetry: RefCell::new(String::new()),
            pending_display: Cell::new(None),
            monitor_size: Cell::new(None),
            windowed: Cell::new(None),
            error: RefCell::new(None),
            arrow: Cell::new(null_mut()),
            cursor: RefCell::new(ViewerCursorState::new()),
            cursor_handle: RefCell::new(None),
            immersive: RefCell::new(ImmersiveKeyState::new()),
            immersive_escaped: Cell::new(false),
            immersive_pref_seen: Cell::new(false),
            ll_hook: Cell::new(null_mut()),
        };
        for _ in 0..5 {
            state.emit_input(ViewerEvent::Wheel {
                delta_x: 0,
                delta_y: 65536,
            });
        }
        assert!(state.shared.stop.is_cancelled());
        assert!(state.error.borrow().is_some());
    }

    #[test]
    fn adjacent_pointer_updates_keep_latest_and_preserve_control_headroom() {
        let (events, mut receiver) = channel(8);
        let state = WindowState {
            pointer_slot: RefCell::default(),
            shared: Arc::new(Shared {
                state: Mutex::new(PresentationSlot::default()),
                client_size: AtomicU64::new(pack_size(1280, 760)),
                stop: CancellationToken::new(),
                closed: CancellationToken::new(),
                destroy_allowed: AtomicBool::new(false),
                playback: PlaybackStatus::default(),
            }),
            events,
            show_overlay: false,
            video_hwnd: Cell::new(null_mut()),
            overlay_hwnd: Cell::new(null_mut()),
            title: Vec::new(),
            waiting_title: Vec::new(),
            generation: Cell::new(1),
            stream_generation: Cell::new(1),
            tracking_mouse: Cell::new(false),
            overlay_tracking_mouse: Cell::new(false),
            input: RefCell::default(),
            overlay: RefCell::new(OverlayState::new(false)),
            overlay_layout: RefCell::new(None),
            overlay_hovered: Cell::new(None),
            overlay_pressed: Cell::new(None),
            overlay_visible: Cell::new(false),
            overlay_last_telemetry: RefCell::new(String::new()),
            pending_display: Cell::new(None),
            monitor_size: Cell::new(None),
            windowed: Cell::new(None),
            error: RefCell::new(None),
            arrow: Cell::new(null_mut()),
            cursor: RefCell::new(ViewerCursorState::new()),
            cursor_handle: RefCell::new(None),
            immersive: RefCell::new(ImmersiveKeyState::new()),
            immersive_escaped: Cell::new(false),
            immersive_pref_seen: Cell::new(false),
            ll_hook: Cell::new(null_mut()),
        };
        for i in 0..32 {
            state.emit_input(ViewerEvent::Pointer {
                x: i * 10,
                y: i * 10,
            });
        }
        assert!(!state.shared.stop.is_cancelled());
        assert!(state.error.borrow().is_none());
        // Control signals and key/wheel input must still fit in the reserved headroom.
        state.emit_signal(WindowSignal::SelectDisplay(2));
        state.emit_input(ViewerEvent::Wheel {
            delta_x: 0,
            delta_y: 65536,
        });
        assert!(!state.shared.stop.is_cancelled());
        assert!(state.error.borrow().is_none());
        let WindowSignal::Pointer(slot) = receiver.try_recv().unwrap() else {
            panic!()
        };
        assert!(matches!(
            slot.lock().unwrap().take(),
            Some((1, ViewerEvent::Pointer { x: 310, y: 310 }, _))
        ));
        let mut saw_select = false;
        let mut saw_wheel = false;
        while let Ok(sig) = receiver.try_recv() {
            match sig {
                WindowSignal::SelectDisplay(2) => saw_select = true,
                WindowSignal::Input {
                    event:
                        ViewerEvent::Wheel {
                            delta_x: 0,
                            delta_y: 65536,
                        },
                    ..
                } => saw_wheel = true,
                _ => {}
            }
        }
        assert!(saw_select && saw_wheel);
    }

    #[test]
    fn cursor_wakeups_adopt_the_latest_stream_before_applying_updates() {
        use super::super::cursor_sync::{CursorShape, CursorShapeKind};

        for delayed in [false, true] {
            let mut slot = PresentationSlot::default();
            let mut cursor = ViewerCursorState::new();
            cursor.set_window_focused(true);
            cursor.set_in_viewport(true);
            let mut window_generation = 0;
            let mut wake = |slot: &mut PresentationSlot, cursor: &mut ViewerCursorState| {
                let delivery = slot.take_cursor(window_generation);
                window_generation = delivery.stream_generation;
                delivery.apply(cursor);
                cursor.effective()
            };
            let shape = CursorShape {
                kind: CursorShapeKind::Color,
                width: 1,
                height: 1,
                pitch: 4,
                hotspot_x: 0,
                hotspot_y: 0,
                data: vec![0, 0, 0, 255],
            };

            slot.bump_generation();
            slot.cursor = Some(CursorUpdate::new(true, Some(shape.clone())));
            assert_eq!(wake(&mut slot, &mut cursor), EffectiveCursor::RemoteShape);
            slot.cursor = Some(CursorUpdate::new(true, Some(shape.clone()))); // A's late wake
            slot.bump_generation(); // B reconnects
            assert!(slot.cursor.is_none());
            if !delayed {
                assert_eq!(wake(&mut slot, &mut cursor), EffectiveCursor::LocalDefault);
            }
            slot.cursor = Some(CursorUpdate::new(false, Some(shape)));

            // A's old CURSOR can arrive first and consume B's update. B's SYNC
            // and then CURSOR must not reset it again.
            for _ in 0..3 {
                assert_eq!(wake(&mut slot, &mut cursor), EffectiveCursor::Hidden);
            }
            assert_eq!(
                cursor.set_window_focused(false),
                EffectiveCursor::LocalDefault
            );
            assert_eq!(cursor.set_window_focused(true), EffectiveCursor::Hidden);
            slot.cursor = Some(CursorUpdate::new(true, None));
            slot.restart_epoch();
            assert_eq!(wake(&mut slot, &mut cursor), EffectiveCursor::RemoteShape);
            slot.cursor = Some(CursorUpdate {
                visible: true,
                clear_shape: true,
                shape: None,
            });
            assert_eq!(wake(&mut slot, &mut cursor), EffectiveCursor::LocalDefault);
        }
    }

    #[test]
    fn overlay_disconnect_defers_destroy_until_destroy_allowed() {
        assert_eq!(
            apply_overlay_hit(ViewerPrefs::default(), OverlayHit::Disconnect),
            OverlayAction::Disconnect
        );
        let (events, mut receiver) = channel(8);
        let state = WindowState {
            pointer_slot: RefCell::default(),
            shared: Arc::new(Shared {
                state: Mutex::new(PresentationSlot::default()),
                client_size: AtomicU64::new(pack_size(1280, 760)),
                stop: CancellationToken::new(),
                closed: CancellationToken::new(),
                destroy_allowed: AtomicBool::new(false),
                playback: PlaybackStatus::default(),
            }),
            events,
            show_overlay: true,
            video_hwnd: Cell::new(null_mut()),
            overlay_hwnd: Cell::new(null_mut()),
            title: Vec::new(),
            waiting_title: Vec::new(),
            generation: Cell::new(1),
            stream_generation: Cell::new(1),
            tracking_mouse: Cell::new(false),
            overlay_tracking_mouse: Cell::new(false),
            input: RefCell::default(),
            overlay: RefCell::new(OverlayState::new(false)),
            overlay_layout: RefCell::new(None),
            overlay_hovered: Cell::new(None),
            overlay_pressed: Cell::new(None),
            overlay_visible: Cell::new(true),
            overlay_last_telemetry: RefCell::new(String::new()),
            pending_display: Cell::new(None),
            monitor_size: Cell::new(None),
            windowed: Cell::new(None),
            error: RefCell::new(None),
            arrow: Cell::new(null_mut()),
            cursor: RefCell::new(ViewerCursorState::new()),
            cursor_handle: RefCell::new(None),
            immersive: RefCell::new(ImmersiveKeyState::new()),
            immersive_escaped: Cell::new(false),
            immersive_pref_seen: Cell::new(false),
            ll_hook: Cell::new(null_mut()),
        };
        state.cursor.borrow_mut().set_window_focused(true);
        let pressed = state.input.borrow_mut().key(0x04, true, false);
        assert!(matches!(
            pressed,
            Some(ViewerEvent::Key {
                usage: 0x04,
                down: true
            })
        ));

        // While `destroy_allowed` is false, Disconnect must hide and cancel `stop` + `closed`
        // without destroying the HWND out from under `HwPresenter`.
        assert!(!state.handle_disconnect(null_mut()));
        assert!(state.shared.stop.is_cancelled());
        assert!(state.shared.closed.is_cancelled());
        assert!(!state.overlay_visible.get());
        assert!(state.immersive_escaped.get());
        assert!(!state.cursor.borrow().window_focused);

        let mut saw_release = false;
        while let Ok(sig) = receiver.try_recv() {
            if matches!(
                sig,
                WindowSignal::Input {
                    event: ViewerEvent::Key {
                        usage: 0x04,
                        down: false,
                    } | ViewerEvent::ReleaseInput,
                    ..
                }
            ) {
                saw_release = true;
            }
        }
        assert!(saw_release, "disconnect teardown must release held input");

        // `WM_CLOSE` also defers until `destroy_allowed` flips to true.
        assert!(!state.handle_close(null_mut()));

        state.shared.destroy_allowed.store(true, Ordering::Release);
        assert!(state.handle_disconnect(null_mut()));
        assert!(state.handle_close(null_mut()));
    }
}

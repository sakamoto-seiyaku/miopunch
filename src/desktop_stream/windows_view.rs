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
        CreateDIBSection, CreateFontW, DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS, DT_CALCRECT,
        DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE, DT_VCENTER,
        DeleteDC, DeleteObject, DrawTextW, EndPaint, FW_MEDIUM, FW_NORMAL, FW_SEMIBOLD, GdiFlush,
        GetDC, GetMonitorInfoW, HBITMAP, HDC, HFONT, MONITOR_DEFAULTTONEAREST, MONITORINFO,
        MonitorFromWindow, OUT_DEFAULT_PRECIS, PAINTSTRUCT, ReleaseDC, ScreenToClient,
        SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
    },
    System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentThreadId},
    UI::{
        Controls::WM_MOUSELEAVE,
        HiDpi::GetDpiForWindow,
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, GetKeyState, ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT,
            TrackMouseEvent, VK_CONTROL, VK_F11, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN,
            VK_MENU, VK_OEM_3, VK_PAUSE, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_S, VK_SHIFT,
            VK_SNAPSHOT,
        },
        WindowsAndMessaging::{
            CREATESTRUCTW, CW_USEDEFAULT, CallNextHookEx, CreateWindowExW, DefWindowProcW,
            DestroyWindow, DispatchMessageW, GWL_STYLE, GWLP_USERDATA, GetClientRect, GetCursorPos,
            GetMessageW, GetWindowLongPtrW, GetWindowPlacement, HHOOK, HTCLIENT, HTTRANSPARENT,
            HWND_TOP, IDC_ARROW, IDC_SIZEALL, IsIconic, IsWindowVisible, KBDLLHOOKSTRUCT,
            KillTimer, LLKHF_EXTENDED, LLKHF_INJECTED, LoadCursorW, MA_NOACTIVATE, MSG,
            PostMessageW, PostQuitMessage, RegisterClassW, SW_HIDE, SW_SHOW, SW_SHOWNOACTIVATE,
            SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE,
            SWP_NOZORDER, SetCursor, SetTimer, SetWindowLongPtrW, SetWindowPlacement, SetWindowPos,
            SetWindowTextW, SetWindowsHookExW, ShowWindow, ULW_ALPHA, UnhookWindowsHookEx,
            UnregisterClassW, UpdateLayeredWindow, WH_KEYBOARD_LL, WINDOWPLACEMENT, WM_APP,
            WM_CANCELMODE, WM_CAPTURECHANGED, WM_CLOSE, WM_DESTROY, WM_DISPLAYCHANGE,
            WM_DPICHANGED, WM_ENTERMENULOOP, WM_ENTERSIZEMOVE, WM_ERASEBKGND, WM_KEYDOWN, WM_KEYUP,
            WM_KILLFOCUS, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP,
            WM_MOUSEACTIVATE, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_MOVE, WM_NCCREATE,
            WM_NCDESTROY, WM_NCHITTEST, WM_PAINT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR,
            WM_SETFOCUS, WM_SHOWWINDOW, WM_SIZE, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER,
            WM_WINDOWPOSCHANGED, WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSW, WS_EX_LAYERED,
            WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_OVERLAPPEDWINDOW, WS_POPUP,
            WS_VISIBLE, WindowFromPoint,
        },
    },
};

use crate::{
    native_desktop_input::StreamInputSuspension, path_selection::MemberPathKind,
    windows_desktop_input::keymap::ScanCode, windows_service::user_bridge::ViewerInputLease,
};

use super::{
    Codec, DisplayTopology, MouseButton, PlaybackStatus, ViewerEvent, ViewerStatus,
    cursor_sync::{
        CursorShape, CursorUpdate, EffectiveCursor, ViewerCursorState, WinCursorHandle,
        scale_cursor_shape, scaled_cursor_dimensions,
    },
    display_routing::next_display_id,
    immersive_keys::{
        ImmersiveKeyState, LlKeyDecision, PhysicalModifiers, decide_ll_keyboard_event,
    },
    viewer_input::{Boundary, LocalAction, LocalKey, ViewerInputState},
    viewer_overlay::{
        ButtonKind, ButtonTone, LabelStyle, OSD_MARGIN_LOGICAL, OsdCorner, OsdHotkeyDecision,
        OsdLayout, OverlayAction, OverlayDisplay, OverlayHit, OverlayLayout, OverlayState,
        PixelRect, apply_overlay_hit, format_overlay_telemetry, handle_osd_hotkey, letterbox_rect,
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
        let host_name = extract_host_name(title);
        let title_wide = wide(title);
        let waiting_wide = wide(&format!("{title} — 等待实时画面"));
        let thread = thread::Builder::new()
            .name("miocube-desktop-viewer".into())
            .spawn(move || {
                let result = run_window(
                    thread_shared.clone(),
                    events_tx,
                    show_overlay,
                    host_name,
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

#[derive(Clone, Copy)]
struct OrbDragState {
    start_screen_x: i32,
    start_screen_y: i32,
    initial_orb_x: i32,
    initial_orb_y: i32,
    dragging: bool,
}

struct WindowState {
    pointer_slot: RefCell<Option<PointerSlot>>,
    shared: Arc<Shared>,
    events: Sender<WindowSignal>,
    show_overlay: bool,
    host_name: String,
    video_hwnd: Cell<HWND>,
    overlay_hwnd: Cell<HWND>,
    osd_hwnd: Cell<HWND>,
    notice_hwnd: Cell<HWND>,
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
    osd_visible: Cell<bool>,
    osd_last_key: RefCell<String>,
    notice_visible: Cell<bool>,
    notice_last_seen: RefCell<Option<String>>,
    notice_active: RefCell<Option<(String, Instant)>>,
    notice_last_key: RefCell<String>,
    orb_drag: Cell<Option<OrbDragState>>,
    local_osd_key: Cell<bool>,
    /// Optimistic display choice awaiting the host's confirmation.
    pending_display: Cell<Option<(u32, Instant)>>,
    /// Last monitor size reported to the session (for `UseClient`).
    monitor_size: Cell<Option<(u32, u32)>>,
    windowed: Cell<Option<(isize, WINDOWPLACEMENT)>>,
    error: RefCell<Option<io::Error>>,
    /// Shared `IDC_ARROW`: the local cursor restored outside the video.
    arrow: Cell<*mut c_void>,
    /// Shared `IDC_SIZEALL`: shown while actively dragging the floating orb.
    sizeall_cursor: Cell<*mut c_void>,
    /// Viewport/focus/overlay-aware synced remote cursor state.
    cursor: RefCell<ViewerCursorState>,
    /// Current remote shape (already scaled for the viewport). Dropped when replaced or on teardown.
    cursor_handle: RefCell<Option<WinCursorHandle>>,
    /// Latest unscaled host cursor shape plus its cached content hash, for live viewport rescaling.
    raw_cursor_shape: RefCell<Option<(u64, CursorShape)>>,
    /// Last `(raw_hash, scaled_w, scaled_h)` used to build `cursor_handle`.
    cursor_build_key: Cell<Option<(u64, u32, u32)>>,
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
        self.overlay_pressed.set(None);
        if self.orb_drag.take().is_some() {
            self.overlay.borrow_mut().orb_dragging = false;
            unsafe {
                ReleaseCapture();
            }
        }
        let overlay = self.overlay_hwnd.get();
        if !overlay.is_null() {
            unsafe {
                ShowWindow(overlay, SW_HIDE);
            }
        }
        self.overlay_visible.set(false);
        let osd = self.osd_hwnd.get();
        if !osd.is_null() {
            unsafe {
                ShowWindow(osd, SW_HIDE);
            }
        }
        self.osd_visible.set(false);
        let notice = self.notice_hwnd.get();
        if !notice.is_null() {
            unsafe {
                ShowWindow(notice, SW_HIDE);
            }
        }
        self.notice_visible.set(false);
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

    /// Resolves `(host_phys_w, host_phys_h, dst_w, dst_h)` for proportional
    /// remote cursor scaling. Uses the active host `DisplayDescriptor` physical
    /// resolution first so a 4K/HiDPI host capped to 1080p encode still scales
    /// cleanly relative to physical desktop coordinates, falling back to the
    /// presented video frame dimensions when topology is unavailable.
    fn cursor_scale_geometry(&self, window: HWND) -> Option<(u32, u32, u32, u32)> {
        let rect = self.video_rect(window)?;
        let dst_w = u32::try_from(rect.width()).ok().filter(|&v| v > 0)?;
        let dst_h = u32::try_from(rect.height()).ok().filter(|&v| v > 0)?;
        let topology = self.shared.playback.snapshot().displays;
        let active_id = self.effective_display(&topology);
        let fallback_frame = self
            .shared
            .lock_state()
            .shown
            .map(|meta| (meta.width, meta.height));
        let (host_w, host_h) = resolve_host_physical_size(&topology, active_id, fallback_frame)?;
        Some((host_w, host_h, dst_w, dst_h))
    }

    /// Rebuilds the cached scaled `HCURSOR` only when the integer target cursor
    /// dimensions `(scaled_w, scaled_h)` or raw shape hash actually changed, so
    /// smooth window resize drags never flicker or churn GDI handles.
    fn rebuild_scaled_cursor_if_needed(&self, window: HWND) {
        if self.raw_cursor_shape.borrow().is_none() {
            return;
        }
        let (host_w, host_h, dst_w, dst_h) =
            self.cursor_scale_geometry(window).unwrap_or((0, 0, 0, 0));
        let (key, scaled) = {
            let borrowed = self.raw_cursor_shape.borrow();
            let Some((raw_hash, raw_shape)) = borrowed.as_ref() else {
                return;
            };
            let (scaled_w, scaled_h) =
                scaled_cursor_dimensions(raw_shape, host_w, host_h, dst_w, dst_h);
            let key = (*raw_hash, scaled_w, scaled_h);
            if self.cursor_build_key.get() == Some(key) {
                return;
            }
            (key, scale_cursor_shape(raw_shape, host_w, host_h, dst_w, dst_h))
        };
        match WinCursorHandle::from_shape(&scaled) {
            Ok(created) => {
                let replaced = self.cursor_handle.replace(Some(created));
                self.cursor_build_key.set(Some(key));
                self.refresh_cursor(window);
                drop(replaced);
            }
            Err(error) => {
                eprintln!(
                    "MioCube failed to build scaled cursor ({}x{}): {error}",
                    scaled.width,
                    scaled.logical_height()
                );
                // Record the failed build key so the 250ms timer does not spin
                // retrying the exact same failing geometry until shape or size changes.
                self.cursor_build_key.set(Some(key));
                let replaced = self.cursor_handle.replace(None);
                self.cursor.borrow_mut().has_custom_shape = false;
                self.refresh_cursor(window);
                drop(replaced);
            }
        }
    }

    /// Both messages are wakeups: adoption and draining must sample the
    /// same stream generation, before touching any window-owned cursor state.
    fn sync_cursor(&self, window: HWND) {
        let mut delivery = self
            .shared
            .lock_state()
            .take_cursor(self.stream_generation.get());
        if !delivery.reset && delivery.update.is_none() {
            self.rebuild_scaled_cursor_if_needed(window);
            return;
        }
        self.stream_generation.set(delivery.stream_generation);
        let mut replace_shape = delivery.reset;
        if delivery.reset {
            *self.raw_cursor_shape.borrow_mut() = None;
            self.cursor_build_key.set(None);
        }
        let mut handle = None;
        let mut next_key = None;
        if let Some(update) = delivery.update.as_mut() {
            if update.clear_shape {
                replace_shape = true;
                *self.raw_cursor_shape.borrow_mut() = None;
                self.cursor_build_key.set(None);
            }
            if let Some(shape) = update.shape.as_ref() {
                replace_shape = true;
                let (host_w, host_h, dst_w, dst_h) =
                    self.cursor_scale_geometry(window).unwrap_or((0, 0, 0, 0));
                let scaled = scale_cursor_shape(shape, host_w, host_h, dst_w, dst_h);
                match WinCursorHandle::from_shape(&scaled) {
                    Ok(created) => {
                        let raw_hash = shape.content_hash();
                        *self.raw_cursor_shape.borrow_mut() = Some((raw_hash, shape.clone()));
                        next_key = Some((raw_hash, scaled.width, scaled.logical_height()));
                        handle = Some(created);
                    }
                    Err(_) => {
                        // Fall back to the local arrow, never a stale image.
                        *self.raw_cursor_shape.borrow_mut() = None;
                        self.cursor_build_key.set(None);
                        update.shape = None;
                        update.clear_shape = true;
                    }
                }
            }
        }
        delivery.apply(&mut self.cursor.borrow_mut());
        let replaced = if replace_shape {
            self.cursor_build_key.set(next_key);
            self.cursor_handle.replace(handle)
        } else {
            None
        };
        if !replace_shape {
            self.rebuild_scaled_cursor_if_needed(window);
        }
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

    /// Overlay snapshot plus a redraw key covering telemetry, displays, codecs, and feedback.
    fn overlay_state(&self, prefs: ViewerPrefs) -> (ViewerStatus, String, Option<u32>) {
        let snapshot = self.shared.playback.snapshot();
        let decode_drops = self.shared.playback.recent_decode_drops();
        let lag_hint = self.overlay.borrow_mut().observe_stream_health(
            &snapshot,
            prefs,
            decode_drops,
            Instant::now(),
        );
        let telemetry = format_overlay_telemetry(&snapshot, prefs.codec);
        let active = self.effective_display(&snapshot.displays);
        let key = format!(
            "{telemetry}\u{1}{lag_hint:?}\u{1}{:?}\u{1}{active:?}\u{1}{:?}\u{1}{:?}\u{1}{:?}\u{1}{:?}\u{1}{:?}\u{1}{:?}\u{1}{:?}\u{1}{:?}\u{1}{}\u{1}{}\u{1}{}",
            snapshot.displays,
            snapshot.supported_codecs,
            prefs.codec,
            prefs.host_display_mode,
            prefs.resolution_cap,
            prefs.target_fps,
            prefs.max_bitrate,
            prefs.custom_max_fps,
            prefs.custom_max_bitrate_mbps,
            prefs.vsync,
            prefs.constant_fps,
            prefs.immersive_keys,
        );
        (snapshot, key, active)
    }

    fn toggle_osd_and_persist(&self, video: HWND) {
        let next = {
            let mut overlay = self.overlay.borrow_mut();
            overlay.toggle_osd();
            overlay.osd_enabled
        };
        let patch = ViewerPrefsPatch::OsdEnabled(next);
        {
            let mut slot = self.shared.lock_state();
            patch.apply(&mut slot.prefs);
        }
        self.emit_signal(WindowSignal::UpdatePrefs(patch));
        if !video.is_null() {
            self.sync_overlay(video, true);
        }
    }

    fn finish_orb_drag_and_persist(&self, video: HWND) -> bool {
        let mut client = RECT::default();
        if unsafe { GetClientRect(video, &mut client) } == 0 {
            self.overlay.borrow_mut().orb_dragging = false;
            return false;
        }
        let client_w = client.right - client.left;
        let client_h = client.bottom - client.top;
        let dpi = unsafe { GetDpiForWindow(video) };
        let dpi = if dpi == 0 { 96 } else { dpi };
        let prev_pos = {
            let st = self.overlay.borrow();
            (st.orb_x_bps, st.orb_y_bps)
        };
        let patch = self
            .overlay
            .borrow_mut()
            .finish_orb_drag(client_w, client_h, dpi);
        let next_pos = {
            let st = self.overlay.borrow();
            (st.orb_x_bps, st.orb_y_bps)
        };
        if next_pos != prev_pos {
            {
                let mut slot = self.shared.lock_state();
                patch.apply(&mut slot.prefs);
            }
            self.emit_signal(WindowSignal::UpdatePrefs(patch));
        }
        true
    }

    fn handle_overlay_hit(&self, hit: OverlayHit) {
        let video = self.video_hwnd.get();
        if video.is_null() {
            return;
        }
        self.release(Boundary::LocalControl);
        if self.overlay.borrow_mut().handle_local_hit(hit) {
            self.overlay_hovered.set(None);
            self.overlay_pressed.set(None);
            self.sync_overlay(video, true);
            return;
        }
        let prefs = self.current_prefs();
        if let Some(patch) = overlay_hit_patch(prefs, hit) {
            let updated_prefs = {
                let mut slot = self.shared.lock_state();
                patch.apply(&mut slot.prefs);
                slot.prefs
            };
            self.overlay
                .borrow_mut()
                .apply_persisted_prefs(&updated_prefs);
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
            OverlayAction::OpenPage(page) => {
                self.overlay.borrow_mut().set_menu_page(page);
                self.overlay_hovered.set(None);
                self.overlay_pressed.set(None);
                self.sync_overlay(video, true);
            }
            OverlayAction::ToggleOsd => {
                self.toggle_osd_and_persist(video);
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

    fn hide_osd(&self) {
        let osd = self.osd_hwnd.get();
        if !osd.is_null() && self.osd_visible.replace(false) {
            unsafe {
                ShowWindow(osd, SW_HIDE);
            }
        }
        self.osd_last_key.borrow_mut().clear();
    }

    /// Synchronizes the independent click-through performance OSD popup window.
    /// Runs regardless of whether the floating orb/dropdown menu is open or hidden.
    fn sync_osd(&self, video: HWND, force_redraw: bool) {
        let osd_hwnd = self.osd_hwnd.get();
        if osd_hwnd.is_null() || !self.show_overlay {
            self.hide_osd();
            return;
        }
        let state_copy = *self.overlay.borrow();
        if !state_copy.show_osd() {
            self.hide_osd();
            return;
        }
        let mut client = RECT::default();
        if unsafe { GetClientRect(video, &mut client) } == 0 {
            self.hide_osd();
            return;
        }
        let client_w = client.right - client.left;
        let client_h = client.bottom - client.top;
        if client_w <= 0 || client_h <= 0 {
            self.hide_osd();
            return;
        }
        let mut origin = POINT { x: 0, y: 0 };
        if unsafe { ClientToScreen(video, &mut origin) } == 0 {
            return;
        }
        let dpi = unsafe { GetDpiForWindow(video) };
        let dpi = if dpi == 0 { 96 } else { dpi };
        let prefs = self.current_prefs();
        let snapshot = self.shared.playback.snapshot();
        let Some(osd) = OsdLayout::build(
            &state_copy,
            client_w,
            client_h,
            dpi,
            &snapshot,
            prefs.codec,
        ) else {
            self.hide_osd();
            return;
        };
        let key = format!(
            "{}\u{1}{:?}\u{1}{:?}\u{1}{client_w}x{client_h}@{dpi}",
            osd.text, osd.corner, osd.route
        );
        if !force_redraw && self.osd_visible.get() && *self.osd_last_key.borrow() == key {
            let (dst_x, dst_y) = paint_osd_origin(origin, client_w, client_h, &osd, dpi);
            // Never steal Z-order (SWP_NOZORDER): the 250ms telemetry timer must
            // never push the click-through OSD above an open dropdown menu.
            unsafe {
                SetWindowPos(
                    osd_hwnd,
                    null_mut(),
                    dst_x,
                    dst_y,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
                );
            }
            return;
        }
        paint_osd_layered(osd_hwnd, origin, client_w, client_h, &osd, dpi);
        *self.osd_last_key.borrow_mut() = key;
        let was_visible = self.osd_visible.replace(true);
        if !was_visible {
            unsafe {
                ShowWindow(osd_hwnd, SW_SHOWNOACTIVATE);
            }
        }
        // Keep the click-through OSD strictly beneath the orb/dropdown popup whenever
        // the overlay popup is visible (especially when the dropdown menu is expanded
        // or the OSD just transitioned from hidden to visible).
        let overlay_hwnd = self.overlay_hwnd.get();
        if self.overlay_visible.get()
            && !overlay_hwnd.is_null()
            && (!was_visible || state_copy.display() == OverlayDisplay::ExpandedBar)
        {
            unsafe {
                SetWindowPos(
                    osd_hwnd,
                    overlay_hwnd,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
        }
    }

    fn hide_notice(&self) {
        let notice = self.notice_hwnd.get();
        if !notice.is_null() && self.notice_visible.replace(false) {
            unsafe {
                ShowWindow(notice, SW_HIDE);
            }
        }
        self.notice_last_key.borrow_mut().clear();
    }

    fn sync_mode_notice(&self, video: HWND, force_redraw: bool) {
        const MODE_NOTICE_TOAST_DURATION: std::time::Duration = std::time::Duration::from_secs(4);
        let notice_hwnd = self.notice_hwnd.get();
        if notice_hwnd.is_null() || !self.show_overlay {
            self.hide_notice();
            return;
        }
        let snapshot = self.shared.playback.snapshot();
        let current = snapshot
            .displays
            .mode_notice
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        {
            let mut last_seen = self.notice_last_seen.borrow_mut();
            if *last_seen != current {
                *last_seen = current.clone();
                if let Some(text) = current {
                    *self.notice_active.borrow_mut() =
                        Some((text, Instant::now() + MODE_NOTICE_TOAST_DURATION));
                } else {
                    *self.notice_active.borrow_mut() = None;
                }
            }
        }
        let active_text = {
            let mut active = self.notice_active.borrow_mut();
            match active.as_ref() {
                Some((text, until)) if Instant::now() < *until => Some(text.clone()),
                Some(_) => {
                    *active = None;
                    None
                }
                None => None,
            }
        };
        let Some(text) = active_text else {
            self.hide_notice();
            return;
        };
        if unsafe { IsWindowVisible(video) == 0 || IsIconic(video) != 0 } {
            self.hide_notice();
            return;
        }
        let mut client = RECT::default();
        if unsafe { GetClientRect(video, &mut client) } == 0 {
            self.hide_notice();
            return;
        }
        let client_w = client.right - client.left;
        let client_h = client.bottom - client.top;
        if client_w <= 0 || client_h <= 0 {
            self.hide_notice();
            return;
        }
        let mut origin = POINT { x: 0, y: 0 };
        if unsafe { ClientToScreen(video, &mut origin) } == 0 {
            return;
        }
        let dpi = unsafe { GetDpiForWindow(video) };
        let dpi = if dpi == 0 { 96 } else { dpi };
        let key = format!("{text}\u{1}{client_w}x{client_h}@{dpi}");
        if !force_redraw && self.notice_visible.get() && *self.notice_last_key.borrow() == key {
            let (dst_x, dst_y) = paint_notice_origin(origin, client_w, client_h, &text, dpi);
            unsafe {
                SetWindowPos(
                    notice_hwnd,
                    null_mut(),
                    dst_x,
                    dst_y,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
                );
            }
            return;
        }
        paint_notice_layered(notice_hwnd, origin, client_w, client_h, &text, dpi);
        *self.notice_last_key.borrow_mut() = key;
        let was_visible = self.notice_visible.replace(true);
        if !was_visible {
            unsafe {
                ShowWindow(notice_hwnd, SW_SHOWNOACTIVATE);
            }
        }
        let overlay_hwnd = self.overlay_hwnd.get();
        if self.overlay_visible.get() && !overlay_hwnd.is_null() {
            unsafe {
                SetWindowPos(
                    notice_hwnd,
                    overlay_hwnd,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
        }
    }

    fn sync_overlay(&self, video: HWND, force_redraw: bool) {
        let overlay = self.overlay_hwnd.get();
        if overlay.is_null() || !self.show_overlay {
            self.hide_overlay();
            self.hide_osd();
            self.hide_notice();
            return;
        }
        let visible = unsafe { IsWindowVisible(video) != 0 };
        let minimized = unsafe { IsIconic(video) != 0 };
        let prefs = self.current_prefs();
        let state_copy = {
            let mut st = self.overlay.borrow_mut();
            st.apply_persisted_prefs(&prefs);
            st.set_owner_visibility(visible, minimized);
            *st
        };
        // Always keep the independent click-through OSD and mode-notice toast synchronized even when the orb is hidden.
        self.sync_osd(video, force_redraw);
        self.sync_mode_notice(video, force_redraw);

        let display = state_copy.display();
        if display != OverlayDisplay::ExpandedBar {
            let was_open = self.cursor.borrow().escape_bar_open;
            self.cursor.borrow_mut().set_escape_bar_open(false);
            if was_open {
                // The menu closed (e.g. minimized or dragged): the synced cursor returns now.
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
        let expected_orb = state_copy.resolved_orb_rect(client_w, client_h, dpi);
        let (snapshot, key, active_display) = if display == OverlayDisplay::ExpandedBar {
            let (snapshot, base_key, active) = self.overlay_state(prefs);
            let full_key = format!(
                "{base_key}\u{1}{client_w}x{client_h}@{dpi}\u{1}{:?}\u{1}{},{}\u{1}{}\u{1}{}",
                state_copy.menu_page,
                expected_orb.left,
                expected_orb.top,
                state_copy.osd_enabled,
                state_copy.fullscreen,
            );
            (snapshot, full_key, active)
        } else {
            (ViewerStatus::default(), String::new(), None)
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
                .filter(|layout| {
                    layout.display == display
                        && (display != OverlayDisplay::FloatingPill
                            || (layout.offset_x == expected_orb.left
                                && layout.offset_y == expected_orb.top
                                && layout.width == expected_orb.width()
                                && layout.height == expected_orb.height()))
                })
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

        let Some(layout) = OverlayLayout::build(
            &state_copy,
            client_w,
            client_h,
            dpi,
            prefs,
            &snapshot,
            &self.host_name,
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
            state_copy.orb_dragging,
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
        // Re-check scaled cursor geometry in case `DisplaysUpdated` changed the
        // host physical display resolution without a local window resize.
        self.rebuild_scaled_cursor_if_needed(video);
        let state_copy = *self.overlay.borrow();
        if state_copy.show_osd() {
            self.sync_osd(video, false);
        }
        if !self.overlay_visible.get() || state_copy.display() != OverlayDisplay::ExpandedBar {
            return;
        }
        let prefs = self.current_prefs();
        let (_, base_key, _) = self.overlay_state(prefs);
        let prefix = format!("{base_key}\u{1}");
        if !self.overlay_last_telemetry.borrow().starts_with(&prefix) {
            self.sync_overlay(video, true);
        }
    }
}

fn run_window(
    shared: Arc<Shared>,
    events: Sender<WindowSignal>,
    show_overlay: bool,
    host_name: String,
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
    let initial_prefs = shared.lock_state().prefs;
    let mut state = Box::new(WindowState {
        pointer_slot: RefCell::default(),
        shared,
        events,
        show_overlay,
        host_name,
        video_hwnd: Cell::new(null_mut()),
        overlay_hwnd: Cell::new(null_mut()),
        osd_hwnd: Cell::new(null_mut()),
        notice_hwnd: Cell::new(null_mut()),
        title,
        waiting_title,
        generation: Cell::new(0),
        stream_generation: Cell::new(0),
        tracking_mouse: Cell::new(false),
        overlay_tracking_mouse: Cell::new(false),
        input: RefCell::default(),
        overlay: RefCell::new(OverlayState::from_prefs(&initial_prefs)),
        overlay_layout: RefCell::new(None),
        overlay_hovered: Cell::new(None),
        overlay_pressed: Cell::new(None),
        overlay_visible: Cell::new(false),
        overlay_last_telemetry: RefCell::new(String::new()),
        osd_visible: Cell::new(false),
        osd_last_key: RefCell::new(String::new()),
        notice_visible: Cell::new(false),
        notice_last_seen: RefCell::new(None),
        notice_active: RefCell::new(None),
        notice_last_key: RefCell::new(String::new()),
        orb_drag: Cell::new(None),
        local_osd_key: Cell::new(false),
        pending_display: Cell::new(None),
        monitor_size: Cell::new(None),
        windowed: Cell::new(None),
        error: RefCell::new(None),
        arrow: Cell::new(null_mut()),
        sizeall_cursor: Cell::new(null_mut()),
        cursor: RefCell::new(ViewerCursorState::new()),
        cursor_handle: RefCell::new(None),
        raw_cursor_shape: RefCell::new(None),
        cursor_build_key: Cell::new(None),
        immersive: RefCell::new(ImmersiveKeyState::new()),
        immersive_escaped: Cell::new(false),
        immersive_pref_seen: Cell::new(false),
        ll_hook: Cell::new(null_mut()),
    });
    let instance = unsafe { GetModuleHandleW(null()) };
    let tid = unsafe { GetCurrentThreadId() };
    let video_class = wide(&format!("MioCubeStreamVideo-{tid}"));
    let overlay_class = wide(&format!("MioCubeStreamOverlay-{tid}"));
    let osd_class = wide(&format!("MioCubeStreamOsd-{tid}"));
    let arrow = unsafe { LoadCursorW(null_mut(), IDC_ARROW) };
    let sizeall = unsafe { LoadCursorW(null_mut(), IDC_SIZEALL) };
    state.arrow.set(arrow);
    state.sizeall_cursor.set(sizeall);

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

    let osd_def = WNDCLASSW {
        style: 0,
        lpfnWndProc: Some(osd_proc),
        hInstance: instance,
        hCursor: arrow,
        lpszClassName: osd_class.as_ptr(),
        ..Default::default()
    };
    if unsafe { RegisterClassW(&osd_def) } == 0 {
        let error = io::Error::last_os_error();
        unsafe {
            UnregisterClassW(overlay_class.as_ptr(), instance);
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
            UnregisterClassW(osd_class.as_ptr(), instance);
            UnregisterClassW(overlay_class.as_ptr(), instance);
            UnregisterClassW(video_class.as_ptr(), instance);
        }
        let _ = started.send(Err(io::Error::other(error.to_string())));
        return Err(error);
    }
    state.video_hwnd.set(window);

    // Independent transparent floating orb + dropdown menu popup owned by `window`.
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
            UnregisterClassW(osd_class.as_ptr(), instance);
            UnregisterClassW(overlay_class.as_ptr(), instance);
            UnregisterClassW(video_class.as_ptr(), instance);
        }
        let _ = started.send(Err(io::Error::other(error.to_string())));
        return Err(error);
    }
    state.overlay_hwnd.set(overlay);

    // Independent click-through performance OSD popup owned by `window`.
    // WS_EX_TRANSPARENT + WM_NCHITTEST(HTTRANSPARENT) guarantees 100% OS-level click-through.
    let osd = unsafe {
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            osd_class.as_ptr(),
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
    if osd.is_null() {
        let error = io::Error::last_os_error();
        state.overlay_hwnd.set(null_mut());
        unsafe {
            DestroyWindow(overlay);
            DestroyWindow(window);
            UnregisterClassW(osd_class.as_ptr(), instance);
            UnregisterClassW(overlay_class.as_ptr(), instance);
            UnregisterClassW(video_class.as_ptr(), instance);
        }
        let _ = started.send(Err(io::Error::other(error.to_string())));
        return Err(error);
    }
    state.osd_hwnd.set(osd);

    let notice = unsafe {
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            osd_class.as_ptr(),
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
    if !notice.is_null() {
        state.notice_hwnd.set(notice);
    }

    let result = if unsafe { SetTimer(window, 1, 250, None) } == 0 {
        let error = io::Error::last_os_error();
        let _ = started.send(Err(io::Error::other(error.to_string())));
        state.notice_hwnd.set(null_mut());
        state.osd_hwnd.set(null_mut());
        state.overlay_hwnd.set(null_mut());
        unsafe {
            if !notice.is_null() {
                DestroyWindow(notice);
            }
            DestroyWindow(osd);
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
        UnregisterClassW(osd_class.as_ptr(), instance);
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
        if wparam as u16 == VK_S {
            let down = matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN);
            let repeat = lparam & (1 << 30) != 0;
            let ctrl = unsafe { GetKeyState(VK_CONTROL as i32) < 0 };
            let alt = unsafe { GetKeyState(VK_MENU as i32) < 0 };
            let shift = unsafe { GetKeyState(VK_SHIFT as i32) < 0 };
            let mut local_osd = state.local_osd_key.get();
            let decision = handle_osd_hotkey(&mut local_osd, down, repeat, ctrl, alt, shift);
            state.local_osd_key.set(local_osd);
            match decision {
                OsdHotkeyDecision::ToggleOsd => {
                    state.release(Boundary::LocalControl);
                    state.toggle_osd_and_persist(window);
                    return 0;
                }
                OsdHotkeyDecision::Swallow => return 0,
                OsdHotkeyDecision::Forward => {}
            }
        }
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
                state.overlay.borrow_mut().reset_lag_session();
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
            // viewport-scaled handle, never warping the local pointer.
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
            state.rebuild_scaled_cursor_if_needed(window);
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
            state.rebuild_scaled_cursor_if_needed(window);
            state.sync_overlay(window, false);
            return 0;
        }
        WM_MOVE | WM_WINDOWPOSCHANGED | WM_SHOWWINDOW | WM_DISPLAYCHANGE => {
            if message == WM_DISPLAYCHANGE {
                state.rebuild_scaled_cursor_if_needed(window);
            }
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
            state.rebuild_scaled_cursor_if_needed(window);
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
            if down && state.overlay.borrow().expanded {
                // Clicking outside the dropdown menu dismisses it without leaking the click.
                state.overlay.borrow_mut().set_expanded(false);
                state.overlay_hovered.set(None);
                state.overlay_pressed.set(None);
                state.sync_immersive();
                state.sync_overlay(window, true);
                state.sync_escape_bar_cursor(window);
                return if matches!(message, WM_XBUTTONDOWN | WM_XBUTTONUP) {
                    1
                } else {
                    0
                };
            }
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
            let osd = state.osd_hwnd.replace(null_mut());
            if !osd.is_null() {
                unsafe {
                    DestroyWindow(osd);
                }
            }
            let notice = state.notice_hwnd.replace(null_mut());
            if !notice.is_null() {
                unsafe {
                    DestroyWindow(notice);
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
            let cursor = if state.orb_drag.get().is_some_and(|drag| drag.dragging)
                && !state.sizeall_cursor.get().is_null()
            {
                state.sizeall_cursor.get()
            } else {
                state.arrow.get()
            };
            unsafe {
                SetCursor(cursor);
            }
            return 1;
        }
        WM_MOUSEMOVE => {
            if let Some(mut drag) = state.orb_drag.get() {
                let mut screen_pt = POINT::default();
                if unsafe { GetCursorPos(&mut screen_pt) } != 0 {
                    let dx = screen_pt.x - drag.start_screen_x;
                    let dy = screen_pt.y - drag.start_screen_y;
                    let started_now = !drag.dragging && OverlayState::is_drag_distance(dx, dy);
                    if started_now {
                        drag.dragging = true;
                        state.overlay_pressed.set(None);
                        state.overlay_hovered.set(Some(OverlayHit::ToggleBar));
                        state.orb_drag.set(Some(drag));
                    }
                    if drag.dragging {
                        let video = state.video_hwnd.get();
                        if !video.is_null() {
                            let mut client = RECT::default();
                            if unsafe { GetClientRect(video, &mut client) } != 0 {
                                let client_w = client.right - client.left;
                                let client_h = client.bottom - client.top;
                                let dpi = unsafe { GetDpiForWindow(video) };
                                let dpi = if dpi == 0 { 96 } else { dpi };
                                state.overlay.borrow_mut().drag_orb_to(
                                    drag.initial_orb_x + dx,
                                    drag.initial_orb_y + dy,
                                    client_w,
                                    client_h,
                                    dpi,
                                );
                                state.sync_overlay(video, started_now);
                                if started_now {
                                    state.sync_immersive();
                                    state.sync_escape_bar_cursor(video);
                                }
                            }
                        }
                    }
                }
                return 0;
            }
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
                // Pointer over the floating orb or dropdown menu: local cursor, immediately.
                state.refresh_cursor(video);
            }
            return 0;
        }
        WM_MOUSELEAVE => {
            state.overlay_tracking_mouse.set(false);
            if state.orb_drag.get().is_some() {
                return 0;
            }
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
            let (hit, initial_orb) = {
                let layout = state.overlay_layout.borrow();
                let hit = layout.as_ref().and_then(|l| l.hit_test(point.x, point.y));
                let orb = layout
                    .as_ref()
                    .map(|l| (l.offset_x + l.orb_rect.left, l.offset_y + l.orb_rect.top));
                (hit, orb)
            };
            if hit == Some(OverlayHit::ToggleBar)
                && let Some((initial_orb_x, initial_orb_y)) = initial_orb
            {
                let mut screen_pt = POINT::default();
                if unsafe { GetCursorPos(&mut screen_pt) } != 0 {
                    state.orb_drag.set(Some(OrbDragState {
                        start_screen_x: screen_pt.x,
                        start_screen_y: screen_pt.y,
                        initial_orb_x,
                        initial_orb_y,
                        dragging: false,
                    }));
                    unsafe {
                        SetCapture(window);
                    }
                }
            }
            state.overlay_pressed.set(hit);
            let video = state.video_hwnd.get();
            if hit.is_some() && !video.is_null() {
                state.sync_overlay(video, true);
            }
            return 0;
        }
        WM_LBUTTONUP => {
            if let Some(drag) = state.orb_drag.take() {
                unsafe {
                    ReleaseCapture();
                }
                state.overlay_pressed.take();
                let video = state.video_hwnd.get();
                if drag.dragging {
                    if !video.is_null() {
                        if state.finish_orb_drag_and_persist(video) {
                            state.sync_overlay(video, true);
                        }
                    } else {
                        state.overlay.borrow_mut().orb_dragging = false;
                    }
                } else {
                    state.handle_overlay_hit(OverlayHit::ToggleBar);
                }
                return 0;
            }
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
        WM_CAPTURECHANGED | WM_CANCELMODE => {
            let had_pressed = state.overlay_pressed.take().is_some();
            let mut needs_sync = had_pressed;
            if let Some(drag) = state.orb_drag.take()
                && drag.dragging
            {
                let video = state.video_hwnd.get();
                if !video.is_null() {
                    state.finish_orb_drag_and_persist(video);
                    needs_sync = true;
                } else {
                    state.overlay.borrow_mut().orb_dragging = false;
                }
            }
            if needs_sync {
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

unsafe extern "system" fn osd_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        osd_proc_inner(window, message, wparam, lparam)
    }))
    .unwrap_or_else(|_| unsafe { DefWindowProcW(window, message, wparam, lparam) })
}

unsafe fn osd_proc_inner(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_NCHITTEST => HTTRANSPARENT as LRESULT,
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        WM_ERASEBKGND => 1,
        _ => unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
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

#[allow(clippy::too_many_arguments)]
fn composite_text_mask_offset(
    canvas: &mut [u32],
    width: i32,
    height: i32,
    mask: &[u32],
    dx: i32,
    dy: i32,
    r: u8,
    g: u8,
    b: u8,
    max_alpha: u8,
) {
    if width <= 0 || height <= 0 {
        return;
    }
    for y in 0..height {
        let dst_y = y + dy;
        if dst_y < 0 || dst_y >= height {
            continue;
        }
        let src_row = (y * width) as usize;
        let dst_row = (dst_y * width) as usize;
        for x in 0..width {
            let dst_x = x + dx;
            if dst_x < 0 || dst_x >= width {
                continue;
            }
            let lum = (mask[src_row + x as usize] >> 8) & 0xff;
            if lum != 0 {
                let a = ((lum * max_alpha as u32 + 127) / 255) as u8;
                let idx = dst_row + dst_x as usize;
                canvas[idx] = blend_over(canvas[idx], r, g, b, a);
            }
        }
    }
}

#[inline]
fn sd_rounded_box(px: f32, py: f32, bx: f32, by: f32, r: f32) -> f32 {
    let qx = px.abs() - bx + r;
    let qy = py.abs() - by + r;
    let ox = qx.max(0.0);
    let oy = qy.max(0.0);
    (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - r
}

#[inline]
fn sd_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let pax = px - ax;
    let pay = py - ay;
    let bax = bx - ax;
    let bay = by - ay;
    let denom = bax * bax + bay * bay;
    let h = if denom > 1e-6 {
        ((pax * bax + pay * bay) / denom).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let dx = pax - bax * h;
    let dy = pay - bay * h;
    (dx * dx + dy * dy).sqrt()
}

/// Renders the exact geometric dual-cube vector mark from `assets/icons/mono/mark-24.svg`:
/// - Back outlined rounded square: `x=10.2, y=3.0, w=10.6, h=10.6, rx=3.0, stroke-width=2.2`
/// - Front filled rounded square:  `x=3.2,  y=9.4, w=11.6, h=11.6, rx=3.2`
fn draw_mio_mark(
    pixels: &mut [u32],
    stride: i32,
    height: i32,
    cx: f32,
    cy: f32,
    icon_size: f32,
    color: (u8, u8, u8, u8),
) {
    let scale = icon_size / 24.0;
    if scale <= 0.0 {
        return;
    }
    let ox = cx - icon_size * 0.5;
    let oy = cy - icon_size * 0.5;
    let x0 = (ox - 1.0).floor().max(0.0) as i32;
    let y0 = (oy - 1.0).floor().max(0.0) as i32;
    let x1 = (ox + icon_size + 1.0).ceil().min(stride as f32) as i32;
    let y1 = (oy + icon_size + 1.0).ceil().min(height as f32) as i32;

    for y in y0..y1 {
        let vy = (y as f32 + 0.5 - oy) / scale;
        let row = (y * stride) as usize;
        for x in x0..x1 {
            let vx = (x as f32 + 0.5 - ox) / scale;
            let d_back_rect = sd_rounded_box(vx - 15.5, vy - 8.3, 5.3, 5.3, 3.0);
            let d_back_px = (d_back_rect.abs() - 1.1) * scale;
            let cov_back = (0.55 - d_back_px).clamp(0.0, 1.0);

            let d_front_px = sd_rounded_box(vx - 9.0, vy - 15.2, 5.8, 5.8, 3.2) * scale;
            let cov_front = (0.55 - d_front_px).clamp(0.0, 1.0);

            let cov = cov_front.max(cov_back);
            if cov <= 0.0 {
                continue;
            }
            let a = ((color.3 as f32) * cov).round() as u8;
            let idx = row + x as usize;
            pixels[idx] = blend_over(pixels[idx], color.0, color.1, color.2, a);
        }
    }
}

fn fill_orb_circle(
    pixels: &mut [u32],
    stride: i32,
    height: i32,
    rect: PixelRect,
    top_color: (u8, u8, u8, u8),
    bot_color: (u8, u8, u8, u8),
    border: (u8, u8, u8, u8),
) {
    let cx = (rect.left + rect.right) as f32 * 0.5;
    let cy = (rect.top + rect.bottom) as f32 * 0.5;
    let radius = (rect.width().min(rect.height()) as f32) * 0.5 - 0.5;
    let x0 = rect.left.max(0);
    let y0 = rect.top.max(0);
    let x1 = rect.right.min(stride);
    let y1 = rect.bottom.min(height);
    if x0 >= x1 || y0 >= y1 || radius <= 0.0 {
        return;
    }

    let lerp_u8 = |a: u8, b: u8, t: f32| -> u8 {
        ((a as f32) + ((b as f32) - (a as f32)) * t).round() as u8
    };

    for y in y0..y1 {
        let dy = y as f32 + 0.5 - cy;
        let row = (y * stride) as usize;
        for x in x0..x1 {
            let dx = x as f32 + 0.5 - cx;
            let dist = (dx * dx + dy * dy).sqrt() - radius;
            if dist >= 0.75 {
                continue;
            }
            let outer_cov = (0.75 - dist).clamp(0.0, 1.0);
            // 145-degree diagonal gradient matching `.mio-orb` CSS.
            let t = (((dx * 0.57 + dy * 0.82) / (radius * 2.0)) + 0.5).clamp(0.0, 1.0);
            let r = lerp_u8(top_color.0, bot_color.0, t);
            let g = lerp_u8(top_color.1, bot_color.1, t);
            let b = lerp_u8(top_color.2, bot_color.2, t);
            let fill_a = ((lerp_u8(top_color.3, bot_color.3, t) as f32) * outer_cov).round() as u8;
            let idx = row + x as usize;
            let mut px_val = blend_over(pixels[idx], r, g, b, fill_a);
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

fn draw_toggle_switch(
    pixels: &mut [u32],
    stride: i32,
    height: i32,
    row_rect: PixelRect,
    checked: bool,
    scale: f32,
) {
    let sw_w = (32.0 * scale).round() as i32;
    let sw_h = (18.0 * scale).round() as i32;
    let right = row_rect.right - (8.0 * scale).round() as i32;
    let left = right - sw_w;
    let cy = (row_rect.top + row_rect.bottom) / 2;
    let top = cy - sw_h / 2;
    let track = PixelRect::new(left, top, right, top + sw_h);
    let track_fill = if checked {
        (10, 132, 255, 255)
    } else {
        (255, 255, 255, 54)
    };
    fill_rounded_rect(
        pixels,
        stride,
        height,
        track,
        sw_h as f32 * 0.5,
        track_fill,
        (0, 0, 0, 0),
    );
    let knob_r = (6.8 * scale).max(2.0);
    let inset = (2.0 * scale) + knob_r;
    let knob_x = if checked {
        right as f32 - inset
    } else {
        left as f32 + inset
    };
    let knob_y = (track.top + track.bottom) as f32 * 0.5;
    fill_circle(
        pixels,
        stride,
        height,
        knob_x,
        knob_y,
        knob_r,
        (255, 255, 255, 255),
    );
}

fn draw_polyline(
    pixels: &mut [u32],
    stride: i32,
    height: i32,
    pts: &[(f32, f32)],
    half_width: f32,
    color: (u8, u8, u8, u8),
) {
    if pts.len() < 2 {
        return;
    }
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for &(x, y) in pts {
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }
    let pad = half_width + 1.5;
    let x0 = (min_x - pad).floor().max(0.0) as i32;
    let y0 = (min_y - pad).floor().max(0.0) as i32;
    let x1 = (max_x + pad).ceil().min(stride as f32) as i32;
    let y1 = (max_y + pad).ceil().min(height as f32) as i32;
    for y in y0..y1 {
        let py = y as f32 + 0.5;
        let row = (y * stride) as usize;
        for x in x0..x1 {
            let px = x as f32 + 0.5;
            let mut d = f32::INFINITY;
            for seg in pts.windows(2) {
                d = d.min(sd_segment(px, py, seg[0].0, seg[0].1, seg[1].0, seg[1].1));
            }
            let dist = d - half_width;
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

fn draw_chevron_right(
    pixels: &mut [u32],
    stride: i32,
    height: i32,
    cx: f32,
    cy: f32,
    scale: f32,
    color: (u8, u8, u8, u8),
) {
    let dx = 2.4 * scale;
    let dy = 3.8 * scale;
    draw_polyline(
        pixels,
        stride,
        height,
        &[(cx - dx, cy - dy), (cx + dx, cy), (cx - dx, cy + dy)],
        0.85 * scale,
        color,
    );
}

fn draw_chevron_left(
    pixels: &mut [u32],
    stride: i32,
    height: i32,
    cx: f32,
    cy: f32,
    scale: f32,
    color: (u8, u8, u8, u8),
) {
    let dx = 2.4 * scale;
    let dy = 3.8 * scale;
    draw_polyline(
        pixels,
        stride,
        height,
        &[(cx + dx, cy - dy), (cx - dx, cy), (cx + dx, cy + dy)],
        0.9 * scale,
        color,
    );
}

fn draw_checkmark(
    pixels: &mut [u32],
    stride: i32,
    height: i32,
    cx: f32,
    cy: f32,
    scale: f32,
    color: (u8, u8, u8, u8),
) {
    draw_polyline(
        pixels,
        stride,
        height,
        &[
            (cx - 4.2 * scale, cy + 0.3 * scale),
            (cx - 1.2 * scale, cy + 3.4 * scale),
            (cx + 4.4 * scale, cy - 3.2 * scale),
        ],
        0.95 * scale,
        color,
    );
}

fn route_dot_color(route: Option<MemberPathKind>) -> (u8, u8, u8, u8) {
    match route {
        Some(MemberPathKind::Direct) => (48, 209, 88, 255),
        Some(MemberPathKind::Relay) => (255, 159, 10, 255),
        None => (152, 152, 159, 230),
    }
}

fn create_ui_font_weight(height_px: i32, weight: i32, mono: bool) -> HFONT {
    let face = if mono {
        wide("Consolas")
    } else {
        wide("Microsoft YaHei UI")
    };
    unsafe {
        CreateFontW(
            -height_px,
            0,
            0,
            0,
            weight,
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

fn measure_text_width(dc: HDC, text: &str) -> i32 {
    let wide_text: Vec<u16> = text.encode_utf16().collect();
    if wide_text.is_empty() {
        return 0;
    }
    let mut r = RECT::default();
    unsafe {
        DrawTextW(
            dc,
            wide_text.as_ptr(),
            wide_text.len() as i32,
            &mut r,
            DT_SINGLELINE | DT_NOPREFIX | DT_CALCRECT,
        );
    }
    (r.right - r.left).max(0)
}

fn paint_overlay_layered(
    overlay: HWND,
    dst_x: i32,
    dst_y: i32,
    layout: &OverlayLayout,
    hovered: Option<OverlayHit>,
    pressed: Option<OverlayHit>,
    orb_dragging: bool,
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

    // 1. Floating circular Mio orb (present in both FloatingPill and ExpandedBar)
    let orb_hovered = hovered == Some(OverlayHit::ToggleBar);
    let orb_pressed = pressed == Some(OverlayHit::ToggleBar);
    let orb_open = layout.display == OverlayDisplay::ExpandedBar;
    let (orb_top, orb_bot, orb_border, orb_icon_alpha) = if orb_open {
        (
            (33, 148, 255, 248),
            (0, 112, 224, 248),
            (140, 204, 255, 195),
            255u8,
        )
    } else if orb_pressed || orb_dragging {
        (
            (48, 52, 64, 246),
            (24, 26, 32, 248),
            (255, 255, 255, 110),
            255u8,
        )
    } else if orb_hovered {
        (
            (40, 43, 52, 236),
            (20, 22, 28, 242),
            (255, 255, 255, 92),
            255u8,
        )
    } else {
        (
            (32, 34, 42, 162),
            (16, 17, 22, 174),
            (255, 255, 255, 58),
            228u8,
        )
    };
    fill_orb_circle(
        pixels,
        layout.width,
        layout.height,
        layout.orb_rect,
        orb_top,
        orb_bot,
        orb_border,
    );
    draw_mio_mark(
        pixels,
        layout.width,
        layout.height,
        (layout.orb_rect.left + layout.orb_rect.right) as f32 * 0.5,
        (layout.orb_rect.top + layout.orb_rect.bottom) as f32 * 0.5,
        16.0 * scale,
        (255, 255, 255, orb_icon_alpha),
    );

    // 2. Dropdown menu panel, separators, segment tracks, buttons & vector icons
    if let Some(menu_rect) = layout.menu_rect {
        fill_rounded_rect(
            pixels,
            layout.width,
            layout.height,
            menu_rect,
            12.0 * scale,
            (24, 24, 27, 242),
            (255, 255, 255, 28),
        );

        for sep in &layout.separators {
            fill_rounded_rect(
                pixels,
                layout.width,
                layout.height,
                *sep,
                0.0,
                (255, 255, 255, 20),
                (0, 0, 0, 0),
            );
        }

        if let Some((dot_x, dot_y, route)) = layout.header_dot {
            fill_circle(
                pixels,
                layout.width,
                layout.height,
                dot_x as f32,
                dot_y as f32,
                3.0 * scale,
                route_dot_color(route),
            );
        }

        for track in &layout.segment_tracks {
            fill_rounded_rect(
                pixels,
                layout.width,
                layout.height,
                *track,
                7.0 * scale,
                (255, 255, 255, 15),
                (0, 0, 0, 0),
            );
        }

        for button in &layout.buttons {
            if matches!(button.kind, ButtonKind::Orb) {
                continue;
            }
            let is_pressed = !button.disabled && pressed == Some(button.hit);
            let is_hovered = !button.disabled && hovered == Some(button.hit);
            match button.kind {
                ButtonKind::Orb => {}
                ButtonKind::Back => {
                    if is_hovered || is_pressed {
                        fill_rounded_rect(
                            pixels,
                            layout.width,
                            layout.height,
                            button.rect,
                            6.0 * scale,
                            (10, 132, 255, if is_pressed { 60 } else { 40 }),
                            (0, 0, 0, 0),
                        );
                    }
                    let cy = (button.rect.top + button.rect.bottom) as f32 * 0.5;
                    draw_chevron_left(
                        pixels,
                        layout.width,
                        layout.height,
                        button.rect.left as f32 + 7.5 * scale,
                        cy,
                        scale,
                        (10, 132, 255, 255),
                    );
                }
                ButtonKind::MenuRow { chevron } => {
                    if is_pressed || is_hovered {
                        fill_rounded_rect(
                            pixels,
                            layout.width,
                            layout.height,
                            button.rect,
                            7.0 * scale,
                            (255, 255, 255, if is_pressed { 34 } else { 20 }),
                            (0, 0, 0, 0),
                        );
                    }
                    if chevron {
                        let cy = (button.rect.top + button.rect.bottom) as f32 * 0.5;
                        draw_chevron_right(
                            pixels,
                            layout.width,
                            layout.height,
                            button.rect.right as f32 - 10.5 * scale,
                            cy,
                            scale,
                            (152, 152, 159, 235),
                        );
                    }
                }
                ButtonKind::DisplayRow => {
                    if is_pressed || is_hovered {
                        fill_rounded_rect(
                            pixels,
                            layout.width,
                            layout.height,
                            button.rect,
                            7.0 * scale,
                            (255, 255, 255, if is_pressed { 34 } else { 20 }),
                            (0, 0, 0, 0),
                        );
                    }
                    if button.checked {
                        let cy = (button.rect.top + button.rect.bottom) as f32 * 0.5;
                        draw_checkmark(
                            pixels,
                            layout.width,
                            layout.height,
                            button.rect.right as f32 - 14.0 * scale,
                            cy,
                            scale,
                            (10, 132, 255, 255),
                        );
                    }
                }
                ButtonKind::SwitchRow { checked } => {
                    if is_pressed || is_hovered {
                        fill_rounded_rect(
                            pixels,
                            layout.width,
                            layout.height,
                            button.rect,
                            7.0 * scale,
                            (255, 255, 255, if is_pressed { 34 } else { 20 }),
                            (0, 0, 0, 0),
                        );
                    }
                    draw_toggle_switch(pixels, layout.width, layout.height, button.rect, checked, scale);
                }
                ButtonKind::Segment => {
                    let (fill, border) = match button.tone {
                        ButtonTone::Disabled => ((255, 255, 255, 6), (0, 0, 0, 0)),
                        ButtonTone::Selected => (
                            if is_pressed {
                                (8, 114, 224, 255)
                            } else {
                                (10, 132, 255, 255)
                            },
                            (0, 0, 0, 0),
                        ),
                        _ => (
                            if is_pressed {
                                (255, 255, 255, 34)
                            } else if is_hovered {
                                (255, 255, 255, 20)
                            } else {
                                (0, 0, 0, 0)
                            },
                            (0, 0, 0, 0),
                        ),
                    };
                    if fill.3 > 0 {
                        fill_rounded_rect(
                            pixels,
                            layout.width,
                            layout.height,
                            button.rect,
                            5.0 * scale,
                            fill,
                            border,
                        );
                    }
                }
                ButtonKind::Chip => {
                    let (fill, border) = match button.tone {
                        ButtonTone::Selected => (
                            if is_pressed {
                                (8, 114, 224, 255)
                            } else {
                                (10, 132, 255, 255)
                            },
                            (130, 196, 255, 140),
                        ),
                        _ => (
                            if is_pressed {
                                (255, 255, 255, 36)
                            } else if is_hovered {
                                (255, 255, 255, 24)
                            } else {
                                (255, 255, 255, 13)
                            },
                            (255, 255, 255, 24),
                        ),
                    };
                    fill_rounded_rect(
                        pixels,
                        layout.width,
                        layout.height,
                        button.rect,
                        5.0 * scale,
                        fill,
                        border,
                    );
                }
                ButtonKind::DangerRow => {
                    if is_pressed || is_hovered {
                        fill_rounded_rect(
                            pixels,
                            layout.width,
                            layout.height,
                            button.rect,
                            7.0 * scale,
                            (255, 69, 58, if is_pressed { 54 } else { 34 }),
                            (0, 0, 0, 0),
                        );
                    }
                }
            }
        }

        // 3. Multi-pass antialiased GDI text compositing
        let font_title = create_ui_font_weight((13.0 * scale).round() as i32, FW_SEMIBOLD as i32, false);
        let font_row = create_ui_font_weight((12.5 * scale).round() as i32, FW_NORMAL as i32, false);
        let font_seg = create_ui_font_weight((11.5 * scale).round() as i32, FW_MEDIUM as i32, false);
        let font_sub = create_ui_font_weight((11.0 * scale).round() as i32, FW_NORMAL as i32, false);
        let font_sec = create_ui_font_weight((10.5 * scale).round() as i32, FW_SEMIBOLD as i32, false);
        unsafe {
            SetBkMode(mask.dc, TRANSPARENT as i32);
            SetTextColor(mask.dc, 0x00FF_FFFF);
        }
        let mut orig_font: HFONT = null_mut();
        let mut select_font = |dc: HDC, font: HFONT| {
            if !font.is_null() {
                let prev = unsafe { SelectObject(dc, font) };
                if orig_font.is_null() && !prev.is_null() {
                    orig_font = prev;
                }
            }
        };

        let row_pad_l = (8.0 * scale).round() as i32;
        let row_pad_r = (8.0 * scale).round() as i32;

        // Pass A: Primary bright text (#F4F4F6)
        mask.pixels_mut().fill(0);
        select_font(mask.dc, font_title);
        for label in &layout.labels {
            if label.style == LabelStyle::HeaderTitle {
                draw_text_line(
                    mask.dc,
                    label.rect,
                    &label.text,
                    DT_SINGLELINE | DT_VCENTER | DT_LEFT | DT_END_ELLIPSIS | DT_NOPREFIX,
                );
            }
        }
        select_font(mask.dc, font_row);
        for button in &layout.buttons {
            match button.kind {
                ButtonKind::MenuRow { .. } | ButtonKind::SwitchRow { .. } => {
                    let r = PixelRect::new(
                        button.rect.left + row_pad_l,
                        button.rect.top,
                        button.rect.right - row_pad_r,
                        button.rect.bottom,
                    );
                    draw_text_line(
                        mask.dc,
                        r,
                        &button.label,
                        DT_SINGLELINE | DT_VCENTER | DT_LEFT | DT_END_ELLIPSIS | DT_NOPREFIX,
                    );
                }
                ButtonKind::DisplayRow => {
                    let mid = button.rect.top + (button.rect.height() * 54) / 100;
                    let r = PixelRect::new(
                        button.rect.left + row_pad_l,
                        button.rect.top + (3.0 * scale).round() as i32,
                        button.rect.right - (26.0 * scale).round() as i32,
                        mid,
                    );
                    draw_text_line(
                        mask.dc,
                        r,
                        &button.label,
                        DT_SINGLELINE | DT_VCENTER | DT_LEFT | DT_END_ELLIPSIS | DT_NOPREFIX,
                    );
                }
                _ => {}
            }
        }
        select_font(mask.dc, font_seg);
        for button in &layout.buttons {
            if matches!(button.kind, ButtonKind::Segment | ButtonKind::Chip)
                && button.tone == ButtonTone::Selected
            {
                draw_text_line(
                    mask.dc,
                    button.rect,
                    &button.label,
                    DT_SINGLELINE | DT_VCENTER | DT_CENTER | DT_NOPREFIX,
                );
            }
        }
        unsafe {
            GdiFlush();
        }
        composite_text_mask(pixels, mask.pixels(), 244, 244, 246, 255);

        // Pass B: Secondary text (#98989F) — meta, right values, display subtitles, unselected segments/chips
        mask.pixels_mut().fill(0);
        select_font(mask.dc, font_sub);
        for label in &layout.labels {
            if label.style == LabelStyle::HeaderMeta {
                draw_text_line(
                    mask.dc,
                    label.rect,
                    &label.text,
                    DT_SINGLELINE | DT_VCENTER | DT_RIGHT | DT_END_ELLIPSIS | DT_NOPREFIX,
                );
            }
        }
        for button in &layout.buttons {
            match button.kind {
                ButtonKind::MenuRow { chevron } => {
                    if let Some(sec) = &button.secondary {
                        let right_inset = if chevron {
                            (18.0 * scale).round() as i32
                        } else {
                            row_pad_r
                        };
                        let r = PixelRect::new(
                            button.rect.left + row_pad_l,
                            button.rect.top,
                            button.rect.right - right_inset,
                            button.rect.bottom,
                        );
                        draw_text_line(
                            mask.dc,
                            r,
                            sec,
                            DT_SINGLELINE | DT_VCENTER | DT_RIGHT | DT_END_ELLIPSIS | DT_NOPREFIX,
                        );
                    }
                }
                ButtonKind::DisplayRow => {
                    if let Some(sec) = &button.secondary {
                        let mid = button.rect.top + (button.rect.height() * 52) / 100;
                        let r = PixelRect::new(
                            button.rect.left + row_pad_l,
                            mid,
                            button.rect.right - (26.0 * scale).round() as i32,
                            button.rect.bottom - (3.0 * scale).round() as i32,
                        );
                        draw_text_line(
                            mask.dc,
                            r,
                            sec,
                            DT_SINGLELINE | DT_VCENTER | DT_LEFT | DT_END_ELLIPSIS | DT_NOPREFIX,
                        );
                    }
                }
                ButtonKind::Segment | ButtonKind::Chip if button.tone == ButtonTone::Normal => {
                    draw_text_line(
                        mask.dc,
                        button.rect,
                        &button.label,
                        DT_SINGLELINE | DT_VCENTER | DT_CENTER | DT_NOPREFIX,
                    );
                }
                _ => {}
            }
        }
        unsafe {
            GdiFlush();
        }
        composite_text_mask(pixels, mask.pixels(), 152, 152, 159, 255);

        // Pass C: Muted section captions (#63636A)
        mask.pixels_mut().fill(0);
        select_font(mask.dc, font_sec);
        for label in &layout.labels {
            if label.style == LabelStyle::SectionTitle {
                draw_text_line(
                    mask.dc,
                    label.rect,
                    &label.text,
                    DT_SINGLELINE | DT_VCENTER | DT_LEFT | DT_NOPREFIX,
                );
            }
        }
        unsafe {
            GdiFlush();
        }
        composite_text_mask(pixels, mask.pixels(), 110, 110, 118, 255);

        // Pass C2: Resolution mode notice (soft amber #F5B951)
        if layout
            .labels
            .iter()
            .any(|l| l.style == LabelStyle::Notice)
        {
            mask.pixels_mut().fill(0);
            select_font(mask.dc, font_sec);
            for label in &layout.labels {
                if label.style == LabelStyle::Notice {
                    draw_text_line(
                        mask.dc,
                        label.rect,
                        &label.text,
                        DT_SINGLELINE | DT_VCENTER | DT_LEFT | DT_END_ELLIPSIS | DT_NOPREFIX,
                    );
                }
            }
            unsafe {
                GdiFlush();
            }
            composite_text_mask(pixels, mask.pixels(), 245, 185, 81, 240);
        }

        // Pass D: Disabled (greyed-out unsupported codecs)
        let has_disabled = layout.buttons.iter().any(|b| b.disabled);
        if has_disabled {
            mask.pixels_mut().fill(0);
            select_font(mask.dc, font_sub);
            for button in &layout.buttons {
                if button.disabled {
                    draw_text_line(
                        mask.dc,
                        button.rect,
                        &button.label,
                        DT_SINGLELINE | DT_VCENTER | DT_CENTER | DT_NOPREFIX,
                    );
                }
            }
            unsafe {
                GdiFlush();
            }
            composite_text_mask(pixels, mask.pixels(), 118, 118, 126, 118);
        }

        // Pass E: Accent blue Back button (#0A84FF)
        if layout.buttons.iter().any(|b| matches!(b.kind, ButtonKind::Back)) {
            mask.pixels_mut().fill(0);
            select_font(mask.dc, font_seg);
            for button in &layout.buttons {
                if matches!(button.kind, ButtonKind::Back) {
                    let r = PixelRect::new(
                        button.rect.left + (14.0 * scale).round() as i32,
                        button.rect.top,
                        button.rect.right,
                        button.rect.bottom,
                    );
                    draw_text_line(
                        mask.dc,
                        r,
                        &button.label,
                        DT_SINGLELINE | DT_VCENTER | DT_LEFT | DT_NOPREFIX,
                    );
                }
            }
            unsafe {
                GdiFlush();
            }
            composite_text_mask(pixels, mask.pixels(), 10, 132, 255, 255);
        }

        // Pass F: Danger red Disconnect row (#FF453A)
        if layout
            .buttons
            .iter()
            .any(|b| matches!(b.kind, ButtonKind::DangerRow))
        {
            mask.pixels_mut().fill(0);
            select_font(mask.dc, font_seg);
            for button in &layout.buttons {
                if matches!(button.kind, ButtonKind::DangerRow) {
                    draw_text_line(
                        mask.dc,
                        button.rect,
                        &button.label,
                        DT_SINGLELINE | DT_VCENTER | DT_CENTER | DT_NOPREFIX,
                    );
                }
            }
            unsafe {
                GdiFlush();
            }
            composite_text_mask(pixels, mask.pixels(), 255, 69, 58, 255);
        }

        if !orig_font.is_null() {
            unsafe {
                SelectObject(mask.dc, orig_font);
            }
        }
        for font in [font_title, font_row, font_seg, font_sub, font_sec] {
            if !font.is_null() {
                unsafe {
                    DeleteObject(font);
                }
            }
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

fn measure_osd_box(
    client_w: i32,
    client_h: i32,
    osd: &OsdLayout,
    dpi: u32,
) -> (i32, i32, i32, i32) {
    let scale = (dpi.max(96) as f32) / 96.0;
    let margin = ((OSD_MARGIN_LOGICAL as f32) * scale).round() as i32;
    let body = osd.text.strip_prefix("● ").unwrap_or(&osd.text);
    let height = osd
        .rect
        .height()
        .max((22.0 * scale).round() as i32)
        .min(client_h.max(1));
    // Measure on a 32bpp DIB surface matching `paint_osd_layered` (instead of a
    // 1bpp monochrome compatible DC) and sum segmented `codec_label` + `rest`
    // widths with generous slack so `DT_END_ELLIPSIS` never clips the right edge.
    let mut text_w = osd.rect.width();
    if let Some(scratch) = DibSurface::new(1, 1) {
        let font = create_ui_font_weight((11.0 * scale).round() as i32, FW_MEDIUM as i32, false);
        let old = if !font.is_null() {
            unsafe { SelectObject(scratch.dc, font) }
        } else {
            null_mut()
        };
        text_w = if let Some(rest) = body.strip_prefix(&osd.codec_label) {
            measure_text_width(scratch.dc, &osd.codec_label) + measure_text_width(scratch.dc, rest)
        } else {
            measure_text_width(scratch.dc, body)
        };
        if !old.is_null() {
            unsafe {
                SelectObject(scratch.dc, old);
            }
        }
        if !font.is_null() {
            unsafe {
                DeleteObject(font);
            }
        }
    }
    let pad_left = (19.0 * scale).round() as i32;
    let pad_right = (10.0 * scale).round() as i32;
    let slack = (8.0 * scale).round() as i32;
    let max_w = (client_w - margin * 2).max(1);
    let width = (pad_left + text_w + pad_right + slack)
        .max((80.0 * scale).round() as i32)
        .min(max_w);
    let local_x = match osd.corner {
        OsdCorner::TopRight => (client_w - margin - width).max(0),
        OsdCorner::TopLeft => margin.min((client_w - width).max(0)),
    };
    let local_y = margin.min((client_h - height).max(0));
    (local_x, local_y, width, height)
}

fn paint_osd_origin(
    origin: POINT,
    client_w: i32,
    client_h: i32,
    osd: &OsdLayout,
    dpi: u32,
) -> (i32, i32) {
    let (local_x, local_y, _, _) = measure_osd_box(client_w, client_h, osd, dpi);
    (origin.x + local_x, origin.y + local_y)
}

fn paint_osd_layered(
    osd_hwnd: HWND,
    origin: POINT,
    client_w: i32,
    client_h: i32,
    osd: &OsdLayout,
    dpi: u32,
) {
    let (local_x, local_y, width, height) = measure_osd_box(client_w, client_h, osd, dpi);
    let dst_x = origin.x + local_x;
    let dst_y = origin.y + local_y;
    let Some(mut canvas) = DibSurface::new(width, height) else {
        return;
    };
    let Some(mut mask) = DibSurface::new(width, height) else {
        return;
    };
    let scale = (dpi.max(96) as f32) / 96.0;
    let pixels = canvas.pixels_mut();

    // Translucent cool-gray frosted glass (`rgba(18, 20, 26, 144)`) + crisp 1px
    // cool-white outline (`rgba(255, 255, 255, 68)`) readable on pure black & white.
    fill_rounded_rect(
        pixels,
        width,
        height,
        PixelRect::new(0, 0, width, height),
        6.0 * scale,
        (18, 20, 26, 144),
        (255, 255, 255, 68),
    );
    fill_circle(
        pixels,
        width,
        height,
        10.5 * scale,
        height as f32 * 0.5,
        2.9 * scale,
        route_dot_color(osd.route),
    );

    let body = osd.text.strip_prefix("● ").unwrap_or(&osd.text);
    let font = create_ui_font_weight((11.0 * scale).round() as i32, FW_MEDIUM as i32, false);
    unsafe {
        SetBkMode(mask.dc, TRANSPARENT as i32);
        SetTextColor(mask.dc, 0x00FF_FFFF);
    }
    let old_font = if !font.is_null() {
        unsafe { SelectObject(mask.dc, font) }
    } else {
        null_mut()
    };

    let text_left = (19.0 * scale).round() as i32;
    let text_right = (width - (8.0 * scale).round() as i32).max(text_left + 1);
    if let Some(rest) = body.strip_prefix(&osd.codec_label) {
        let codec_w = measure_text_width(mask.dc, &osd.codec_label);
        let codec_rect = PixelRect::new(
            text_left,
            0,
            (text_left + codec_w + (2.0 * scale).round() as i32).min(text_right),
            height,
        );
        draw_text_line(
            mask.dc,
            codec_rect,
            &osd.codec_label,
            DT_SINGLELINE | DT_VCENTER | DT_LEFT | DT_NOPREFIX,
        );
        unsafe {
            GdiFlush();
        }
        composite_text_mask_offset(pixels, width, height, mask.pixels(), 0, 1, 0, 0, 0, 145);
        composite_text_mask(pixels, mask.pixels(), 142, 206, 255, 255);

        mask.pixels_mut().fill(0);
        let rest_rect = PixelRect::new((text_left + codec_w).min(text_right), 0, text_right, height);
        draw_text_line(
            mask.dc,
            rest_rect,
            rest,
            DT_SINGLELINE | DT_VCENTER | DT_LEFT | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
        unsafe {
            GdiFlush();
        }
        composite_text_mask_offset(pixels, width, height, mask.pixels(), 0, 1, 0, 0, 0, 145);
        composite_text_mask(pixels, mask.pixels(), 248, 249, 252, 255);
    } else {
        let text_rect = PixelRect::new(text_left, 0, text_right, height);
        draw_text_line(
            mask.dc,
            text_rect,
            body,
            DT_SINGLELINE | DT_VCENTER | DT_LEFT | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
        unsafe {
            GdiFlush();
        }
        composite_text_mask_offset(pixels, width, height, mask.pixels(), 0, 1, 0, 0, 0, 145);
        composite_text_mask(pixels, mask.pixels(), 248, 249, 252, 255);
    }

    if !old_font.is_null() {
        unsafe {
            SelectObject(mask.dc, old_font);
        }
    }
    if !font.is_null() {
        unsafe {
            DeleteObject(font);
        }
    }

    let screen_dc = unsafe { GetDC(null_mut()) };
    if !screen_dc.is_null() {
        let pt_dst = POINT { x: dst_x, y: dst_y };
        let pt_src = POINT { x: 0, y: 0 };
        let size = SIZE {
            cx: width,
            cy: height,
        };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        unsafe {
            UpdateLayeredWindow(
                osd_hwnd, screen_dc, &pt_dst, &size, canvas.dc, &pt_src, 0, &blend, ULW_ALPHA,
            );
            ReleaseDC(null_mut(), screen_dc);
        }
    }
}

fn measure_notice_box(client_w: i32, client_h: i32, text: &str, dpi: u32) -> (i32, i32, i32, i32) {
    let scale = (dpi.max(96) as f32) / 96.0;
    let pad_x = (12.0 * scale).round() as i32;
    let height = (28.0 * scale).round() as i32;
    let margin = (10.0 * scale).round() as i32;
    let max_w = (client_w - margin * 2).max((120.0 * scale).round() as i32);
    let mut text_w = (text.chars().count() as f32 * 10.5 * scale).round() as i32;
    if let Some(surface) = DibSurface::new(1, 1) {
        let font = create_ui_font_weight((11.5 * scale).round() as i32, FW_MEDIUM as i32, false);
        let old_font = if !font.is_null() {
            unsafe { SelectObject(surface.dc, font) }
        } else {
            null_mut()
        };
        let measured = measure_text_width(surface.dc, text);
        if measured > 0 {
            text_w = measured + (6.0 * scale).round() as i32;
        }
        if !old_font.is_null() {
            unsafe {
                SelectObject(surface.dc, old_font);
            }
        }
        if !font.is_null() {
            unsafe {
                DeleteObject(font);
            }
        }
    }
    let width = (text_w + pad_x * 2).clamp((120.0 * scale).round() as i32, max_w);
    let local_x = ((client_w - width) / 2).max(margin);
    let top_offset = (40.0 * scale).round() as i32;
    let local_y = top_offset.min((client_h - height - margin).max(margin));
    (local_x, local_y, width, height)
}

fn paint_notice_origin(
    origin: POINT,
    client_w: i32,
    client_h: i32,
    text: &str,
    dpi: u32,
) -> (i32, i32) {
    let (local_x, local_y, _, _) = measure_notice_box(client_w, client_h, text, dpi);
    (origin.x + local_x, origin.y + local_y)
}

fn paint_notice_layered(
    notice_hwnd: HWND,
    origin: POINT,
    client_w: i32,
    client_h: i32,
    text: &str,
    dpi: u32,
) {
    let (local_x, local_y, width, height) = measure_notice_box(client_w, client_h, text, dpi);
    let dst_x = origin.x + local_x;
    let dst_y = origin.y + local_y;
    let Some(mut canvas) = DibSurface::new(width, height) else {
        return;
    };
    let Some(mut mask) = DibSurface::new(width, height) else {
        return;
    };
    let scale = (dpi.max(96) as f32) / 96.0;
    let pixels = canvas.pixels_mut();
    fill_rounded_rect(
        pixels,
        width,
        height,
        PixelRect::new(0, 0, width, height),
        7.0 * scale,
        (18, 20, 26, 176),
        (255, 255, 255, 76),
    );
    let font = create_ui_font_weight((11.5 * scale).round() as i32, FW_MEDIUM as i32, false);
    unsafe {
        SetBkMode(mask.dc, TRANSPARENT as i32);
        SetTextColor(mask.dc, 0x00FF_FFFF);
    }
    let old_font = if !font.is_null() {
        unsafe { SelectObject(mask.dc, font) }
    } else {
        null_mut()
    };
    let pad_x = (12.0 * scale).round() as i32;
    let text_rect = PixelRect::new(pad_x, 0, (width - pad_x).max(pad_x + 1), height);
    draw_text_line(
        mask.dc,
        text_rect,
        text,
        DT_SINGLELINE | DT_VCENTER | DT_CENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
    );
    unsafe {
        GdiFlush();
    }
    composite_text_mask_offset(pixels, width, height, mask.pixels(), 0, 1, 0, 0, 0, 150);
    composite_text_mask(pixels, mask.pixels(), 248, 249, 252, 255);
    if !old_font.is_null() {
        unsafe {
            SelectObject(mask.dc, old_font);
        }
    }
    if !font.is_null() {
        unsafe {
            DeleteObject(font);
        }
    }
    let screen_dc = unsafe { GetDC(null_mut()) };
    if !screen_dc.is_null() {
        let pt_dst = POINT { x: dst_x, y: dst_y };
        let pt_src = POINT { x: 0, y: 0 };
        let size = SIZE {
            cx: width,
            cy: height,
        };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        unsafe {
            UpdateLayeredWindow(
                notice_hwnd, screen_dc, &pt_dst, &size, canvas.dc, &pt_src, 0, &blend, ULW_ALPHA,
            );
            ReleaseDC(null_mut(), screen_dc);
        }
    }
}

/// Resolves the active host display's physical `(width, height)` for cursor
/// scaling, falling back to primary / first display and finally to the latest
/// presented video frame dimensions when topology is unavailable.
fn resolve_host_physical_size(
    topology: &DisplayTopology,
    active_display_id: Option<u32>,
    fallback_frame: Option<(u32, u32)>,
) -> Option<(u32, u32)> {
    active_display_id
        .and_then(|id| topology.displays.iter().find(|d| d.id == id))
        .or_else(|| topology.displays.iter().find(|d| d.primary))
        .or_else(|| topology.displays.first())
        .and_then(|d| (d.width > 0 && d.height > 0).then_some((d.width, d.height)))
        .or_else(|| fallback_frame.filter(|&(w, h)| w > 0 && h > 0))
}

fn extract_host_name(title: &str) -> String {
    let trimmed = title.trim();
    let stripped = trimmed
        .strip_prefix("MioCube · ")
        .or_else(|| trimmed.strip_prefix("MioCube — "))
        .or_else(|| trimmed.strip_prefix("MioCube - "))
        .unwrap_or(trimmed);
    let head = stripped
        .split(" — ")
        .next()
        .unwrap_or(stripped)
        .trim();
    if head.is_empty() {
        "MioCube".to_owned()
    } else {
        head.to_owned()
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
            host_name: "LAPTOP".into(),
            video_hwnd: Cell::new(null_mut()),
            overlay_hwnd: Cell::new(null_mut()),
            osd_hwnd: Cell::new(null_mut()),
            notice_hwnd: Cell::new(null_mut()),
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
            osd_visible: Cell::new(false),
            osd_last_key: RefCell::new(String::new()),
            notice_visible: Cell::new(false),
            notice_last_seen: RefCell::new(None),
            notice_active: RefCell::new(None),
            notice_last_key: RefCell::new(String::new()),
            orb_drag: Cell::new(None),
            local_osd_key: Cell::new(false),
            pending_display: Cell::new(None),
            monitor_size: Cell::new(None),
            windowed: Cell::new(None),
            error: RefCell::new(None),
            arrow: Cell::new(null_mut()),
            sizeall_cursor: Cell::new(null_mut()),
            cursor: RefCell::new(ViewerCursorState::new()),
            cursor_handle: RefCell::new(None),
            raw_cursor_shape: RefCell::new(None),
            cursor_build_key: Cell::new(None),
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
            host_name: "LAPTOP".into(),
            video_hwnd: Cell::new(null_mut()),
            overlay_hwnd: Cell::new(null_mut()),
            osd_hwnd: Cell::new(null_mut()),
            notice_hwnd: Cell::new(null_mut()),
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
            osd_visible: Cell::new(false),
            osd_last_key: RefCell::new(String::new()),
            notice_visible: Cell::new(false),
            notice_last_seen: RefCell::new(None),
            notice_active: RefCell::new(None),
            notice_last_key: RefCell::new(String::new()),
            orb_drag: Cell::new(None),
            local_osd_key: Cell::new(false),
            pending_display: Cell::new(None),
            monitor_size: Cell::new(None),
            windowed: Cell::new(None),
            error: RefCell::new(None),
            arrow: Cell::new(null_mut()),
            sizeall_cursor: Cell::new(null_mut()),
            cursor: RefCell::new(ViewerCursorState::new()),
            cursor_handle: RefCell::new(None),
            raw_cursor_shape: RefCell::new(None),
            cursor_build_key: Cell::new(None),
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
            host_name: "LAPTOP".into(),
            video_hwnd: Cell::new(null_mut()),
            overlay_hwnd: Cell::new(null_mut()),
            osd_hwnd: Cell::new(null_mut()),
            notice_hwnd: Cell::new(null_mut()),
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
            osd_visible: Cell::new(false),
            osd_last_key: RefCell::new(String::new()),
            notice_visible: Cell::new(false),
            notice_last_seen: RefCell::new(None),
            notice_active: RefCell::new(None),
            notice_last_key: RefCell::new(String::new()),
            orb_drag: Cell::new(None),
            local_osd_key: Cell::new(false),
            pending_display: Cell::new(None),
            monitor_size: Cell::new(None),
            windowed: Cell::new(None),
            error: RefCell::new(None),
            arrow: Cell::new(null_mut()),
            sizeall_cursor: Cell::new(null_mut()),
            cursor: RefCell::new(ViewerCursorState::new()),
            cursor_handle: RefCell::new(None),
            raw_cursor_shape: RefCell::new(None),
            cursor_build_key: Cell::new(None),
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

    #[test]
    fn host_physical_size_prefers_active_display_over_encoded_frame() {
        use super::super::DisplayDescriptor;

        let disp1 = DisplayDescriptor {
            id: 1,
            name: "主屏".into(),
            width: 3072,
            height: 1920,
            refresh_hz: 120,
            origin_x: 0,
            origin_y: 0,
            primary: true,
            device_name: "\\\\.\\DISPLAY1".into(),
        };
        let disp2 = DisplayDescriptor {
            id: 2,
            name: "副屏".into(),
            width: 2560,
            height: 1440,
            refresh_hz: 60,
            origin_x: 3072,
            origin_y: 0,
            primary: false,
            device_name: "\\\\.\\DISPLAY2".into(),
        };
        let topo = DisplayTopology {
            displays: vec![disp1, disp2],
            active_display_id: Some(1),
            mode_notice: None,
        };
        // Even when the encoded stream is capped to 1920x1080, denominator stays physical 3072x1920
        assert_eq!(
            resolve_host_physical_size(&topo, Some(1), Some((1920, 1080))),
            Some((3072, 1920))
        );
        // Active display override picks display 2
        assert_eq!(
            resolve_host_physical_size(&topo, Some(2), Some((1920, 1080))),
            Some((2560, 1440))
        );
        // Unknown active id falls back to primary
        assert_eq!(
            resolve_host_physical_size(&topo, Some(99), Some((1920, 1080))),
            Some((3072, 1920))
        );
        // Empty topology falls back to presented frame size
        assert_eq!(
            resolve_host_physical_size(&DisplayTopology::default(), None, Some((1920, 1080))),
            Some((1920, 1080))
        );
    }

    #[test]
    fn toggle_osd_and_persist_emits_patch_and_updates_prefs() {
        let (events, mut receiver) = channel(8);
        let initial_prefs = ViewerPrefs {
            osd_enabled: false,
            orb_x_bps: Some(5_000),
            orb_y_bps: Some(4_000),
            ..ViewerPrefs::default()
        };
        let state = WindowState {
            pointer_slot: RefCell::default(),
            shared: Arc::new(Shared {
                state: Mutex::new(PresentationSlot {
                    prefs: initial_prefs,
                    ..PresentationSlot::default()
                }),
                client_size: AtomicU64::new(pack_size(1280, 760)),
                stop: CancellationToken::new(),
                closed: CancellationToken::new(),
                destroy_allowed: AtomicBool::new(false),
                playback: PlaybackStatus::default(),
            }),
            events,
            show_overlay: true,
            host_name: "LAPTOP".into(),
            video_hwnd: Cell::new(null_mut()),
            overlay_hwnd: Cell::new(null_mut()),
            osd_hwnd: Cell::new(null_mut()),
            notice_hwnd: Cell::new(null_mut()),
            title: Vec::new(),
            waiting_title: Vec::new(),
            generation: Cell::new(1),
            stream_generation: Cell::new(1),
            tracking_mouse: Cell::new(false),
            overlay_tracking_mouse: Cell::new(false),
            input: RefCell::default(),
            overlay: RefCell::new(OverlayState::from_prefs(&initial_prefs)),
            overlay_layout: RefCell::new(None),
            overlay_hovered: Cell::new(None),
            overlay_pressed: Cell::new(None),
            overlay_visible: Cell::new(false),
            overlay_last_telemetry: RefCell::new(String::new()),
            osd_visible: Cell::new(false),
            osd_last_key: RefCell::new(String::new()),
            notice_visible: Cell::new(false),
            notice_last_seen: RefCell::new(None),
            notice_active: RefCell::new(None),
            notice_last_key: RefCell::new(String::new()),
            orb_drag: Cell::new(None),
            local_osd_key: Cell::new(false),
            pending_display: Cell::new(None),
            monitor_size: Cell::new(None),
            windowed: Cell::new(None),
            error: RefCell::new(None),
            arrow: Cell::new(null_mut()),
            sizeall_cursor: Cell::new(null_mut()),
            cursor: RefCell::new(ViewerCursorState::new()),
            cursor_handle: RefCell::new(None),
            raw_cursor_shape: RefCell::new(None),
            cursor_build_key: Cell::new(None),
            immersive: RefCell::new(ImmersiveKeyState::new()),
            immersive_escaped: Cell::new(false),
            immersive_pref_seen: Cell::new(false),
            ll_hook: Cell::new(null_mut()),
        };
        assert_eq!(state.overlay.borrow().orb_x_bps, Some(5_000));
        assert_eq!(state.overlay.borrow().orb_y_bps, Some(4_000));
        assert!(!state.overlay.borrow().osd_enabled);

        state.toggle_osd_and_persist(null_mut());
        assert!(state.overlay.borrow().osd_enabled);
        assert!(state.current_prefs().osd_enabled);
        assert!(matches!(
            receiver.try_recv(),
            Ok(WindowSignal::UpdatePrefs(ViewerPrefsPatch::OsdEnabled(true)))
        ));

        state.toggle_osd_and_persist(null_mut());
        assert!(!state.overlay.borrow().osd_enabled);
        assert!(!state.current_prefs().osd_enabled);
        assert!(matches!(
            receiver.try_recv(),
            Ok(WindowSignal::UpdatePrefs(ViewerPrefsPatch::OsdEnabled(false)))
        ));

        // Peer-projected custom cap changes invalidate the overlay redraw key.
        let default_key = state.overlay_state(ViewerPrefs::default()).1;
        let peer_240 = ViewerPrefs::default().with_peer_caps(
            miocube_types::desktop_stream::PeerStreamCaps {
                custom_max_fps: Some(240),
                custom_max_bitrate_mbps: Some(200),
            },
        );
        let custom_key = state.overlay_state(peer_240).1;
        assert_ne!(
            default_key, custom_key,
            "peer-projected custom cap update must invalidate overlay redraw cache key"
        );
    }
}

//! A dedicated Win32 experiment window. BGRA is a presentation/readback boundary,
//! not evidence of hardware decoding; the decoder must establish that separately.
use std::{
    cell::{Cell, RefCell},
    io,
    mem::size_of,
    ptr::{null, null_mut},
    sync::{Arc, Mutex, mpsc},
    thread::{self, JoinHandle},
};

use tokio::{
    sync::{
        mpsc::{Receiver, Sender, channel},
        watch,
    },
    time::Instant,
};
use tokio_util::sync::CancellationToken;
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLACK_BRUSH, BeginPaint, DC_BRUSH, DEFAULT_GUI_FONT,
        DIB_RGB_COLORS, DT_CENTER, DT_END_ELLIPSIS, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER,
        DrawTextW, EndPaint, ExcludeClipRect, FillRect, GDI_ERROR, GdiFlush, GetMonitorInfoW,
        GetStockObject, HALFTONE, HDC, InvalidateRect, MONITOR_DEFAULTTONEAREST, MONITORINFO,
        MonitorFromWindow, PAINTSTRUCT, RestoreDC, SRCCOPY, SaveDC, ScreenToClient, SelectObject,
        SetBkMode, SetBrushOrgEx, SetDCBrushColor, SetStretchBltMode, SetTextColor, StretchDIBits,
        TRANSPARENT,
    },
    System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentThreadId},
    UI::{
        Controls::WM_MOUSELEAVE,
        HiDpi::GetDpiForWindow,
        Input::KeyboardAndMouse::{
            GetFocus, GetKeyState, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_CONTROL, VK_F11,
            VK_MENU, VK_OEM_3, VK_PAUSE, VK_SNAPSHOT,
        },
        WindowsAndMessaging::{
            CREATESTRUCTW, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW,
            DestroyWindow, DispatchMessageW, GWL_STYLE, GWLP_USERDATA, GetClientRect, GetCursorPos,
            GetMessageW, GetWindowLongPtrW, GetWindowPlacement, IDC_ARROW, KillTimer, LoadCursorW,
            MSG, PostMessageW, PostQuitMessage, RegisterClassW, SW_SHOW, SWP_FRAMECHANGED,
            SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetTimer, SetWindowLongPtrW,
            SetWindowPlacement, SetWindowPos, SetWindowTextW, ShowWindow, UnregisterClassW,
            WINDOWPLACEMENT, WM_APP, WM_CANCELMODE, WM_CAPTURECHANGED, WM_CLOSE, WM_DESTROY,
            WM_ENTERMENULOOP, WM_ENTERSIZEMOVE, WM_ERASEBKGND, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS,
            WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEMOVE,
            WM_MOUSEWHEEL, WM_NCCREATE, WM_NCDESTROY, WM_PAINT, WM_RBUTTONDOWN, WM_RBUTTONUP,
            WM_SIZE, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER, WNDCLASSW, WS_MAXIMIZE,
            WS_OVERLAPPEDWINDOW, WS_POPUP,
        },
    },
};

use super::{
    Codec, MouseButton, PlaybackStatus, ViewerEvent, ViewerStatus,
    presentation::Presentation,
    viewer_input::{BarCodecChoice, Boundary, LocalAction, LocalKey, ViewerInputState},
    windows_evidence::{PaintPoint, Timeline, micros},
};

const WM_STREAM_IMAGE: u32 = WM_APP + 1;

/// Top-down BGRA pixels copied/read back from the actual decoded image.
pub struct BgraFrame {
    pub sequence: u64,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub pixels: Vec<u8>,
}

impl BgraFrame {
    fn validate(&self) -> io::Result<()> {
        let valid = self.width != 0
            && self.height != 0
            && self.height <= i32::MAX as u32
            && self.stride / 4 <= i32::MAX as u32
            && self.stride % 4 == 0
            && self
                .width
                .checked_mul(4)
                .is_some_and(|row| row <= self.stride)
            && self
                .stride
                .checked_mul(self.height)
                .is_some_and(|size| usize::try_from(size).ok() == Some(self.pixels.len()));
        if valid {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid top-down BGRA frame",
            ))
        }
    }

    fn desktop_picture(&mut self, codec: Codec, expected: (u32, u32)) -> io::Result<()> {
        self.validate()?;
        let (width, height) = expected;
        match (codec, self.width, self.height) {
            (_, w, h) if (w, h) == (width, height) => Ok(()),
            // Hardware AV1 encoders (notably AMD AMF 1080p/64x16 alignment) can
            // pad coded pictures at the right/bottom edges. Present and address
            // only the negotiated visible desktop rectangle.
            (Codec::Av1, w, h)
                if w >= width
                    && w < width.saturating_add(64)
                    && h >= height
                    && h < height.saturating_add(16) =>
            {
                self.pixels.truncate(self.stride as usize * height as usize);
                self.width = width;
                self.height = height;
                Ok(())
            }
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "decoded picture {}x{} does not match negotiated desktop resolution {}x{}",
                    self.width, self.height, width, height
                ),
            )),
        }
    }
}

struct Shared {
    image: Mutex<ImageSlot>,
    stop: CancellationToken,
    closed: CancellationToken,
    playback: PlaybackStatus,
}

struct Picture {
    frame: BgraFrame,
    decode_started: std::time::Instant,
}

#[derive(Default)]
struct ImageSlot {
    window: usize,
    notified: bool,
    presentation: Presentation<Picture>,
    paint_trace: Option<(Instant, Timeline<PaintPoint>)>,
}

impl ImageSlot {
    fn notify(&mut self) -> io::Result<()> {
        if self.window == 0 || self.notified {
            return Ok(());
        }
        if unsafe { PostMessageW(self.window as HWND, WM_STREAM_IMAGE, 0, 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        self.notified = true;
        Ok(())
    }
}

pub(super) struct WindowEvent {
    pub generation: u64,
    pub event: ViewerEvent,
    pub created: Instant,
}

/// The UI thread owns every Win32 object. Decode/network threads only replace
/// one pending frame. Dropping this handle closes and joins this window alone.
pub(super) struct ViewerWindow {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<io::Result<()>>>,
}

/// Decode workers can publish frames without owning the window thread.
pub(super) struct ViewerPresentation(Arc<Shared>);

pub(super) struct BarCodecControl {
    pub nsh: watch::Receiver<Option<Codec>>,
    pub bar: watch::Sender<Option<BarCodecChoice>>,
}

impl ViewerWindow {
    pub fn spawn(
        title: &str,
        playback: PlaybackStatus,
        codec: Option<BarCodecControl>,
        input_suspension: Option<crate::native_desktop_input::StreamInputSuspension>,
    ) -> io::Result<(Self, Receiver<WindowEvent>)> {
        let shared = Arc::new(Shared {
            image: Mutex::new(ImageSlot::default()),
            stop: CancellationToken::new(),
            closed: CancellationToken::new(),
            playback,
        });
        let (events, receiver) = channel(256);
        let (started, startup) = mpsc::sync_channel(1);
        let waiting_title = format!("{title} — 等待实时画面");
        let waiting_title: Vec<u16> = waiting_title.encode_utf16().chain(Some(0)).collect();
        let title: Vec<u16> = title.encode_utf16().chain(Some(0)).collect();
        let state = shared.clone();
        let thread = thread::Builder::new()
            .name("miocube-stream-view".into())
            .spawn(move || {
                let _closed = state.closed.clone().drop_guard();
                let _input_suspension = input_suspension;
                run_window(state, events, codec, title, waiting_title, started)
            })?;
        let window = Self {
            shared,
            thread: Some(thread),
        };
        startup
            .recv()
            .map_err(|_| io::Error::other("viewer window thread stopped during startup"))??;
        Ok((window, receiver))
    }

    pub fn presentation(&self) -> ViewerPresentation {
        ViewerPresentation(self.shared.clone())
    }

    pub fn start_paint_trace(&self, watch_started: Instant) {
        self.shared.image.lock().unwrap().paint_trace = Some((watch_started, Timeline::new()));
    }

    pub fn next_generation(&self) -> io::Result<(u64, Option<Timeline<PaintPoint>>)> {
        let mut slot = self.shared.image.lock().unwrap();
        slot.presentation.restart();
        slot.notify()?;
        Ok((
            slot.presentation.generation,
            slot.paint_trace.take().map(|(_, points)| points),
        ))
    }

    pub fn restart_epoch(&self) -> io::Result<u64> {
        let mut slot = self.shared.image.lock().unwrap();
        slot.presentation.restart();
        slot.notify()?;
        Ok(slot.presentation.generation)
    }

    pub fn close(&self) {
        self.shared.stop.cancel();
        let slot = self.shared.image.lock().unwrap();
        if slot.window != 0 {
            unsafe { PostMessageW(slot.window as HWND, WM_CLOSE, 0, 0) };
        }
    }

    pub fn closed(&self) -> CancellationToken {
        self.shared.closed.clone()
    }

    /// Wait for the user to close the window, or call `close` first.
    pub fn join(mut self) -> io::Result<()> {
        self.thread
            .take()
            .unwrap()
            .join()
            .map_err(|_| io::Error::other("viewer window thread panicked"))?
    }
}

impl ViewerPresentation {
    /// Supersedes any unpainted frame; it never queues one UI message per frame.
    pub fn present(
        &self,
        generation: u64,
        codec: Codec,
        expected_size: (u32, u32),
        mut frame: BgraFrame,
        decode_started: std::time::Instant,
    ) -> io::Result<()> {
        frame.desktop_picture(codec, expected_size)?;
        let mut slot = self.0.image.lock().unwrap();
        if self.0.stop.is_cancelled() || self.0.closed.is_cancelled() {
            return Ok(());
        }
        if slot.presentation.queue(
            generation,
            Picture {
                frame,
                decode_started,
            },
        ) {
            slot.notify()?;
        }
        Ok(())
    }

    pub fn presented_sequence(&self, generation: u64) -> Option<u64> {
        let slot = self.0.image.lock().unwrap();
        let presentation = &slot.presentation;
        if !presentation.accepts_input(generation) {
            return None;
        }
        presentation.shown.as_ref().map(|picture| picture.frame.sequence)
    }
}

impl Drop for ViewerWindow {
    fn drop(&mut self) {
        self.close();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[derive(Clone, Copy)]
struct Windowed {
    style: isize,
    placement: WINDOWPLACEMENT,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BarAction {
    Fullscreen,
    Codec(Codec),
    Disconnect,
}

struct Bar {
    rect: RECT,
    row: i32,
    can_switch: bool,
}

impl Bar {
    fn buttons(&self) -> impl Iterator<Item = (BarAction, RECT)> + '_ {
        let segments: &[(BarAction, i32, i32)] = if self.can_switch {
            &[
                (BarAction::Fullscreen, 0, 29),
                (BarAction::Codec(Codec::Av1), 29, 45),
                (BarAction::Codec(Codec::Hevc), 45, 61),
                (BarAction::Codec(Codec::H264), 61, 77),
                (BarAction::Disconnect, 77, 100),
            ]
        } else {
            &[
                (BarAction::Fullscreen, 0, 50),
                (BarAction::Disconnect, 50, 100),
            ]
        };
        let width = self.rect.right - self.rect.left;
        segments.iter().map(move |&(action, left, right)| {
            (
                action,
                RECT {
                    left: self.rect.left + width * left / 100,
                    right: self.rect.left + width * right / 100,
                    top: self.rect.top,
                    bottom: self.rect.bottom.min(self.row),
                },
            )
        })
    }

    fn hit(&self, point: POINT) -> Option<BarAction> {
        self.buttons()
            .find_map(|(action, bounds)| contains(bounds, point).then_some(action))
    }

    fn paint(
        &self,
        dc: HDC,
        playback: &ViewerStatus,
        fullscreen: bool,
        hovered: Option<BarAction>,
        pressed: Option<BarAction>,
    ) {
        // COLORREF is 0x00BBGGRR.
        let brush = unsafe { GetStockObject(DC_BRUSH) };
        let text = |label: &str, mut rect: RECT, color| {
            let utf16: Vec<u16> = label.encode_utf16().collect();
            unsafe {
                SetTextColor(dc, color);
                DrawTextW(
                    dc,
                    utf16.as_ptr(),
                    utf16.len() as i32,
                    &mut rect,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
                );
            }
        };
        unsafe {
            SelectObject(dc, GetStockObject(DEFAULT_GUI_FONT));
            SetBkMode(dc, TRANSPARENT as i32);
            SetDCBrushColor(dc, 0x28221d);
            FillRect(dc, &self.rect, brush);
        }
        for (action, mut rect) in self.buttons() {
            let label = match action {
                BarAction::Fullscreen if fullscreen => "退出全屏 (F11)",
                BarAction::Fullscreen => "全屏 (F11)",
                BarAction::Codec(codec) => codec.label(),
                BarAction::Disconnect => "断开连接",
            };
            let selected =
                matches!(action, BarAction::Codec(codec) if playback.codec == Some(codec));
            let color = if pressed == Some(action) {
                0x886332
            } else if hovered == Some(action) {
                0x64503b
            } else if selected {
                0x68502c
            } else {
                0x3c3229
            };
            rect.left += 1;
            rect.right -= 1;
            rect.top += 1;
            rect.bottom -= 1;
            unsafe {
                SetDCBrushColor(dc, color);
                FillRect(dc, &rect, brush);
            }
            text(label, rect, 0xf6f5f2);
        }
        use crate::path_selection::MemberPathKind::{Direct, Relay};
        let route = match playback.route {
            Some(Direct) => "直连",
            Some(Relay) => "中继",
            None => "路径未知",
        };
        let rtt = playback.rtt_ms.map_or("—".into(), |ms| format!("{ms} ms"));
        let codec = playback.codec.map_or("—", Codec::label);
        let stats = format!(
            "{codec}  ·  {} FPS  ·  RTT {rtt}  ·  {route}     |     Ctrl+Alt+~",
            playback.fps
        );
        text(
            &stats,
            RECT {
                top: self.row,
                ..self.rect
            },
            0xdbcec1,
        );
    }
}

fn contains(rect: RECT, point: POINT) -> bool {
    point.x >= rect.left && point.x < rect.right && point.y >= rect.top && point.y < rect.bottom
}

fn contains_rect(outer: RECT, inner: RECT) -> bool {
    inner.left >= outer.left
        && inner.right <= outer.right
        && inner.top >= outer.top
        && inner.bottom <= outer.bottom
}

struct WindowState {
    shared: Arc<Shared>,
    events: Sender<WindowEvent>,
    title: Vec<u16>,
    waiting_title: Vec<u16>,
    generation: Cell<u64>,
    tracking_mouse: Cell<bool>,
    input: RefCell<ViewerInputState>,
    windowed: Cell<Option<Windowed>>,
    codec: Option<BarCodecControl>,
    bar_pressed: Cell<Option<BarAction>>,
    bar_hovered: Cell<Option<BarAction>>,
    error: RefCell<Option<io::Error>>,
}

impl WindowState {
    fn fail(&self, error: io::Error) {
        let mut failure = self.error.borrow_mut();
        if failure.is_none() {
            *failure = Some(error);
        }
        self.shared.stop.cancel();
    }

    fn emit(&self, event: ViewerEvent) {
        if let Err(error) = self.events.try_send(WindowEvent {
            generation: self.generation.get(),
            event,
            created: Instant::now(),
        }) {
            // Continuing after dropping a key-up could leave the host holding
            // input. The consumer must terminate the session on `closed`.
            self.fail(io::Error::other(format!(
                "viewer event queue unavailable: {error}"
            )));
        }
    }

    fn release(&self, boundary: Boundary) {
        for event in self.input.borrow_mut().boundary(boundary) {
            self.emit(event);
        }
    }

    fn bar(&self, window: HWND) -> Option<Bar> {
        if !self.input.borrow().bar_visible() {
            return None;
        }
        let mut client = RECT::default();
        if unsafe { GetClientRect(window, &mut client) } == 0 || client.right <= 0 {
            return None;
        }
        let dpi = unsafe { GetDpiForWindow(window) }.max(96) as i32;
        let width = client.right.min(620 * dpi / 96);
        let left = (client.right - width) / 2;
        Some(Bar {
            rect: RECT {
                left,
                top: 0,
                right: left + width,
                bottom: client.bottom.min(64 * dpi / 96),
            },
            row: 35 * dpi / 96,
            can_switch: self.codec.is_some(),
        })
    }

    fn repaint_bar(&self, window: HWND) {
        if let Some(bar) = self.bar(window) {
            unsafe { InvalidateRect(window, &bar.rect, 0) };
        }
    }

    fn local_action(&self, window: HWND, action: LocalAction) {
        if action == LocalAction::None {
            return;
        }
        self.release(Boundary::LocalControl);
        self.bar_pressed.set(None);
        self.bar_hovered.set(None);
        match action {
            LocalAction::ToggleBar => self.input.borrow_mut().toggle_bar(),
            LocalAction::ToggleFullscreen => {
                if let Err(error) = self.toggle_fullscreen(window) {
                    self.fail(error);
                }
            }
            LocalAction::None => unreachable!(),
        }
        // Exposing the bar's old rectangle must repaint the retained picture.
        unsafe { InvalidateRect(window, null(), 0) };
    }

    fn toggle_fullscreen(&self, window: HWND) -> io::Result<()> {
        const FLAGS: u32 = SWP_FRAMECHANGED | SWP_NOZORDER | SWP_NOACTIVATE;
        if let Some(saved) = self.windowed.take() {
            self.input.borrow_mut().set_fullscreen(false);
            if unsafe {
                SetWindowLongPtrW(window, GWL_STYLE, saved.style) == 0
                    || SetWindowPlacement(window, &saved.placement) == 0
                    || SetWindowPos(
                        window,
                        null_mut(),
                        0,
                        0,
                        0,
                        0,
                        FLAGS | SWP_NOMOVE | SWP_NOSIZE,
                    ) == 0
            } {
                return Err(io::Error::last_os_error());
            }
        } else {
            let style = unsafe { GetWindowLongPtrW(window, GWL_STYLE) };
            let mut placement = WINDOWPLACEMENT {
                length: size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            let mut monitor = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if unsafe {
                GetWindowPlacement(window, &mut placement) == 0
                    || GetMonitorInfoW(
                        MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST),
                        &mut monitor,
                    ) == 0
            } {
                return Err(io::Error::last_os_error());
            }
            self.windowed.set(Some(Windowed { placement, style }));
            self.input.borrow_mut().set_fullscreen(true);
            let area = monitor.rcMonitor;
            // Keep the HWND, paint slot and decoder. Reframe the existing
            // window without hiding it, erasing it, or forcing a redraw.
            let style =
                (style & !((WS_OVERLAPPEDWINDOW | WS_MAXIMIZE) as isize)) | WS_POPUP as isize;
            if unsafe {
                SetWindowLongPtrW(window, GWL_STYLE, style) == 0
                    || SetWindowPos(
                        window,
                        null_mut(),
                        area.left,
                        area.top,
                        area.right - area.left,
                        area.bottom - area.top,
                        FLAGS,
                    ) == 0
            } {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    fn bar_click(&self, window: HWND, point: POINT, message: u32) -> bool {
        let bar = self.bar(window);
        let hit = bar.as_ref().and_then(|bar| bar.hit(point));
        let on_bar = bar.is_some_and(|bar| contains(bar.rect, point));
        if on_bar {
            self.release(Boundary::LocalControl);
        }
        if message == WM_LBUTTONDOWN {
            self.bar_pressed.set(hit);
            if on_bar {
                self.repaint_bar(window);
            }
        } else if message == WM_LBUTTONUP
            && let Some(pressed) = self.bar_pressed.take()
        {
            self.repaint_bar(window);
            if hit == Some(pressed) {
                match pressed {
                    BarAction::Fullscreen => {
                        self.local_action(window, LocalAction::ToggleFullscreen)
                    }
                    BarAction::Codec(codec) => {
                        if let Some(command) = &self.codec {
                            let choice = BarCodecChoice::new(codec, &command.nsh);
                            command.bar.send_replace(Some(choice));
                            self.repaint_bar(window);
                        }
                    }
                    BarAction::Disconnect => unsafe {
                        DestroyWindow(window);
                    },
                }
            }
            return true;
        }
        on_bar
    }

    fn viewport(&self, window: HWND) -> Option<RECT> {
        let (width, height) = {
            let slot = self.shared.image.lock().unwrap();
            let presentation = &slot.presentation;
            if !presentation.accepts_input(self.generation.get()) {
                return None;
            }
            let frame = &presentation.shown.as_ref()?.frame;
            (frame.width, frame.height)
        };
        let mut rect = RECT::default();
        if unsafe { GetClientRect(window, &mut rect) } == 0 {
            return None;
        }
        image_rect(rect.right, rect.bottom, width, height)
    }

    fn image_point(&self, window: HWND, point: POINT) -> Option<RECT> {
        if unsafe { GetFocus() } != window
            || self.bar_pressed.get().is_some()
            || self
                .bar(window)
                .is_some_and(|bar| contains(bar.rect, point))
        {
            return None;
        }
        self.viewport(window).filter(|rect| contains(*rect, point))
    }

    fn cursor_in_image(&self, window: HWND) -> bool {
        let mut point = POINT::default();
        (unsafe { GetCursorPos(&mut point) != 0 && ScreenToClient(window, &mut point) != 0 })
            && self.image_point(window, point).is_some()
    }

    fn pointer(&self, window: HWND, point: POINT) -> bool {
        let Some(rect) = self.image_point(window, point) else {
            self.release(Boundary::LocalControl);
            return false;
        };
        self.emit(ViewerEvent::Pointer {
            x: normalized(point.x - rect.left, rect.right - rect.left),
            y: normalized(point.y - rect.top, rect.bottom - rect.top),
        });
        true
    }

    fn paint(&self, window: HWND) {
        let mut paint = PAINTSTRUCT::default();
        let dc = unsafe { BeginPaint(window, &mut paint) };
        if dc.is_null() {
            self.fail(io::Error::last_os_error());
            return;
        }
        let bar = self.bar(window);
        let paint_video = bar
            .as_ref()
            .is_none_or(|bar| !contains_rect(bar.rect, paint.rcPaint));
        let clip = if let Some(bar) = &bar
            && paint_video
        {
            unsafe {
                let saved = SaveDC(dc);
                if saved == 0 {
                    EndPaint(window, &paint);
                    self.fail(io::Error::other("could not save viewer paint state"));
                    return;
                }
                ExcludeClipRect(
                    dc,
                    bar.rect.left,
                    bar.rect.top,
                    bar.rect.right,
                    bar.rect.bottom,
                );
                Some(saved)
            }
        } else {
            None
        };
        let generation = self.generation.get();
        let display = self.shared.image.lock().unwrap()
            .presentation
            .image(generation);
        let frame = display.as_ref().map(|picture| &picture.frame);
        let mut client = RECT::default();
        let viewport = frame.and_then(|frame| {
            if unsafe { GetClientRect(window, &mut client) } == 0 {
                return None;
            }
            image_rect(client.right, client.bottom, frame.width, frame.height)
        });
        let mut drawn = false;
        if !paint_video {
            // A toolbar-only refresh is not a new video presentation.
        } else if let (Some(frame), Some(rect)) = (frame, viewport) {
            // Use averaged RGB when resizing the decoded image. GDI's
            // monochrome stretch mode can turn white glyphs on dark pixels black.
            if (rect.right - rect.left != frame.width as i32
                || rect.bottom - rect.top != frame.height as i32)
                && unsafe {
                    SetStretchBltMode(dc, HALFTONE as i32) == 0
                        || SetBrushOrgEx(dc, rect.left, rect.top, null_mut()) == 0
                }
            {
                unsafe { EndPaint(window, &paint) };
                self.fail(io::Error::other(
                    "could not configure color-preserving window scaling",
                ));
                return;
            }
            // Painting black inside the video rectangle before every blit can
            // expose a black frame to the compositor. Clear only the gutters.
            let brush = unsafe { GetStockObject(BLACK_BRUSH) };
            for (left, top, right, bottom) in [
                (0, 0, client.right, rect.top),
                (0, rect.bottom, client.right, client.bottom),
                (0, rect.top, rect.left, rect.bottom),
                (rect.right, rect.top, client.right, rect.bottom),
            ] {
                if left < right && top < bottom {
                    let gutter = RECT {
                        left,
                        top,
                        right,
                        bottom,
                    };
                    unsafe { FillRect(dc, &gutter, brush) };
                }
            }
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: (frame.stride / 4) as i32,
                    biHeight: -(frame.height as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    ..Default::default()
                },
                ..Default::default()
            };
            let lines = unsafe {
                StretchDIBits(
                    dc,
                    rect.left,
                    rect.top,
                    rect.right - rect.left,
                    rect.bottom - rect.top,
                    0,
                    0,
                    frame.width as i32,
                    frame.height as i32,
                    frame.pixels.as_ptr().cast(),
                    &info,
                    DIB_RGB_COLORS,
                    SRCCOPY,
                )
            };
            if lines == 0 || lines == GDI_ERROR || unsafe { GdiFlush() } == 0 {
                self.fail(io::Error::other("BGRA window drawing failed"));
            } else {
                drawn = true;
            }
        } else {
            unsafe { FillRect(dc, &paint.rcPaint, GetStockObject(BLACK_BRUSH)) };
        }
        if let Some(clip) = clip {
            unsafe { RestoreDC(dc, clip) };
        }
        if let Some(bar) = bar {
            let fullscreen = self.input.borrow().fullscreen();
            bar.paint(
                dc,
                &self.shared.playback.snapshot(),
                fullscreen,
                self.bar_hovered.get(),
                self.bar_pressed.get(),
            );
        }
        unsafe { EndPaint(window, &paint) };
        if drawn && let Some(picture) = display {
            let mut slot = self.shared.image.lock().unwrap();
            let was_live = slot.presentation.live;
            let sequence = picture.frame.sequence;
            let latency_start = picture.decode_started;
            if !slot.presentation.painted(generation, picture) {
                return;
            }
            self.shared.playback.presented(latency_start);
            if let Some((started, trace)) = &mut slot.paint_trace {
                trace.record(PaintPoint {
                    sequence,
                    viewer_paint_us: micros(started.elapsed()),
                });
            }
            drop(slot);
            if !was_live {
                unsafe {
                    SetWindowTextW(window, self.title.as_ptr());
                }
            }
            self.emit(ViewerEvent::Presented {
                media_epoch: 0,
                sequence,
            });
        }
    }
}

fn run_window(
    shared: Arc<Shared>,
    events: Sender<WindowEvent>,
    codec: Option<BarCodecControl>,
    title: Vec<u16>,
    waiting_title: Vec<u16>,
    started: mpsc::SyncSender<io::Result<()>>,
) -> io::Result<()> {
    let mut state = Box::new(WindowState {
        shared,
        events,
        title,
        waiting_title,
        generation: Cell::new(0),
        tracking_mouse: Cell::new(false),
        input: RefCell::default(),
        windowed: Cell::new(None),
        codec,
        bar_pressed: Cell::new(None),
        bar_hovered: Cell::new(None),
        error: RefCell::new(None),
    });
    let instance = unsafe { GetModuleHandleW(null()) };
    let class: Vec<u16> = format!("MioCubeStreamExperiment-{}", unsafe {
        GetCurrentThreadId()
    })
    .encode_utf16()
    .chain(Some(0))
    .collect();
    let definition = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(window_proc),
        hInstance: instance,
        hCursor: unsafe { LoadCursorW(null_mut(), IDC_ARROW) },
        lpszClassName: class.as_ptr(),
        ..Default::default()
    };
    if unsafe { RegisterClassW(&definition) } == 0 {
        let _ = started.send(Err(io::Error::last_os_error()));
        return Err(io::Error::other("register viewer window class failed"));
    }
    let window = unsafe {
        CreateWindowExW(
            0,
            class.as_ptr(),
            state.waiting_title.as_ptr(),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1280,
            760,
            null_mut(),
            null_mut(),
            instance,
            (&mut *state as *mut WindowState).cast(),
        )
    };
    let result = if window.is_null() {
        let _ = started.send(Err(io::Error::last_os_error()));
        Err(io::Error::other("create viewer window failed"))
    } else if unsafe { SetTimer(window, 1, 100, None) } == 0 {
        let error = io::Error::last_os_error();
        let _ = started.send(Err(io::Error::other(error.to_string())));
        unsafe {
            DestroyWindow(window);
        }
        Err(error)
    } else {
        state.shared.image.lock().unwrap().window = window as usize;
        unsafe {
            ShowWindow(window, SW_SHOW);
        }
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
            // No TranslateMessage: text/IME processing belongs to a future
            // text-input contract, not this physical-key experiment.
            unsafe {
                DispatchMessageW(&message);
            }
        }
        state.error.borrow_mut().take().map_or(Ok(()), Err)
    };
    unsafe {
        UnregisterClassW(class.as_ptr(), instance);
    }
    result
}

unsafe extern "system" fn window_proc(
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
    // These are local even when the pointer is outside the picture, the
    // stream is reconnecting, or an earlier key press reached the peer.
    if matches!(message, WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP) {
        let key = match wparam as u16 {
            VK_OEM_3 => Some(LocalKey::Grave),
            VK_F11 => Some(LocalKey::Fullscreen),
            _ => None,
        };
        if let Some(key) = key {
            let down = matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN);
            let repeat = lparam & (1 << 30) != 0;
            let ctrl_alt =
                unsafe { GetKeyState(VK_CONTROL as i32) < 0 && GetKeyState(VK_MENU as i32) < 0 };
            let action = state
                .input
                .borrow_mut()
                .local_key(key, down, repeat, ctrl_alt);
            if let Some(action) = action {
                state.local_action(window, action);
                return 0;
            }
        }
    }
    match message {
        WM_TIMER => {
            if state.shared.stop.is_cancelled() {
                unsafe {
                    DestroyWindow(window);
                }
            } else {
                state.repaint_bar(window);
            }
            return 0;
        }
        WM_STREAM_IMAGE => {
            let generation = {
                let mut image = state.shared.image.lock().unwrap();
                image.notified = false;
                image.presentation.generation
            };
            if state.generation.get() != generation {
                state.release(Boundary::StreamEnded);
                state.generation.set(generation);
                unsafe {
                    SetWindowTextW(window, state.waiting_title.as_ptr());
                }
            }
            unsafe {
                InvalidateRect(window, null(), 0);
            }
            return 0;
        }
        WM_ERASEBKGND => return 1, // The paint owns the image and gutters; never erase the video.
        WM_PAINT => {
            state.paint(window);
            return 0;
        }
        WM_SIZE => {
            unsafe {
                InvalidateRect(window, null(), 0);
            }
            return 0;
        }
        WM_KILLFOCUS | WM_CANCELMODE | WM_ENTERMENULOOP | WM_ENTERSIZEMOVE | WM_CAPTURECHANGED => {
            state.bar_pressed.set(None);
            state.release(if message == WM_KILLFOCUS {
                Boundary::FocusLost
            } else {
                Boundary::Cancelled
            });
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
            let point = client_point(lparam);
            let hovered = state.bar(window).and_then(|bar| bar.hit(point));
            if state.bar_hovered.replace(hovered) != hovered {
                state.repaint_bar(window);
            }
            state.pointer(window, point);
            return 0;
        }
        WM_MOUSELEAVE => {
            state.tracking_mouse.set(false);
            state.bar_pressed.set(None);
            if state.bar_hovered.take().is_some() {
                state.repaint_bar(window);
            }
            state.release(Boundary::PointerLeft);
            return 0;
        }
        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_MBUTTONDOWN | WM_MBUTTONUP | WM_RBUTTONDOWN
        | WM_RBUTTONUP => {
            let down = matches!(message, WM_LBUTTONDOWN | WM_MBUTTONDOWN | WM_RBUTTONDOWN);
            let point = client_point(lparam);
            if state.bar_click(window, point, message) {
                return 0;
            }
            let button = match message {
                WM_LBUTTONDOWN | WM_LBUTTONUP => MouseButton::Left,
                WM_MBUTTONDOWN | WM_MBUTTONUP => MouseButton::Middle,
                _ => MouseButton::Right,
            };
            let forward = down || state.input.borrow().button_held(button);
            if forward
                && state.pointer(window, point)
                && let Some(event) = state.input.borrow_mut().button(button, down)
            {
                state.emit(event);
            }
            return 0;
        }
        WM_MOUSEWHEEL => {
            let mut point = client_point(lparam);
            if unsafe { ScreenToClient(window, &mut point) } != 0 && state.pointer(window, point) {
                state.emit(ViewerEvent::Wheel {
                    delta: (wparam >> 16) as u16 as i16,
                });
            }
            return 0;
        }
        WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP => {
            let down = matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN);
            if (!down || state.cursor_in_image(window))
                && let Some(usage) = key_usage(wparam, lparam)
            {
                let repeat = lparam & (1 << 30) != 0;
                if wparam == VK_PAUSE as usize {
                    // Pause has no ordinary break sequence on Windows.
                    if down && !repeat {
                        state.emit(ViewerEvent::Key { usage, down: true });
                        state.emit(ViewerEvent::Key { usage, down: false });
                    }
                } else if let Some(event) = state.input.borrow_mut().key(usage, down, repeat) {
                    state.emit(event);
                }
            }
            return 0;
        }
        WM_CLOSE => {
            unsafe {
                DestroyWindow(window);
            }
            return 0;
        }
        WM_DESTROY => {
            state.shared.stop.cancel();
            {
                let mut slot = state.shared.image.lock().unwrap();
                slot.window = 0;
                slot.presentation = Presentation::default();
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

fn client_point(lparam: LPARAM) -> POINT {
    POINT {
        x: lparam as u16 as i16 as i32,
        y: (lparam >> 16) as u16 as i16 as i32,
    }
}

fn normalized(value: i32, extent: i32) -> u16 {
    if extent <= 1 {
        return 0;
    }
    (i64::from(value.clamp(0, extent - 1)) * 65535 / i64::from(extent - 1)) as u16
}

fn image_rect(width: i32, height: i32, image_width: u32, image_height: u32) -> Option<RECT> {
    if width <= 0 || height <= 0 {
        return None;
    }
    let (w, h) = if i64::from(width) * i64::from(image_height)
        <= i64::from(height) * i64::from(image_width)
    {
        (
            width,
            (i64::from(width) * i64::from(image_height) / i64::from(image_width)).max(1) as i32,
        )
    } else {
        (
            (i64::from(height) * i64::from(image_width) / i64::from(image_height)).max(1) as i32,
            height,
        )
    };
    let (left, top) = ((width - w) / 2, (height - h) / 2);
    Some(RECT {
        left,
        top,
        right: left + w,
        bottom: top + h,
    })
}

fn key_usage(virtual_key: WPARAM, data: LPARAM) -> Option<u16> {
    if virtual_key == VK_PAUSE as usize {
        return Some(0x48);
    }
    if virtual_key == VK_SNAPSHOT as usize {
        return Some(0x46);
    }
    let scan = ((data >> 16) & 0x7f) as u16 | if data & (1 << 24) != 0 { 0x100 } else { 0 };
    SCAN_USAGES
        .iter()
        .find_map(|&(code, usage)| (code == scan).then_some(usage))
}

// USB HID keyboard page 7; same PC Set 1 mapping as windows_desktop_input.
const SCAN_USAGES: &[(u16, u16)] = &[
    (0x01, 0x29),
    (0x02, 0x1e),
    (0x03, 0x1f),
    (0x04, 0x20),
    (0x05, 0x21),
    (0x06, 0x22),
    (0x07, 0x23),
    (0x08, 0x24),
    (0x09, 0x25),
    (0x0a, 0x26),
    (0x0b, 0x27),
    (0x0c, 0x2d),
    (0x0d, 0x2e),
    (0x0e, 0x2a),
    (0x0f, 0x2b),
    (0x10, 0x14),
    (0x11, 0x1a),
    (0x12, 0x08),
    (0x13, 0x15),
    (0x14, 0x17),
    (0x15, 0x1c),
    (0x16, 0x18),
    (0x17, 0x0c),
    (0x18, 0x12),
    (0x19, 0x13),
    (0x1a, 0x2f),
    (0x1b, 0x30),
    (0x1c, 0x28),
    (0x1d, 0xe0),
    (0x1e, 0x04),
    (0x1f, 0x16),
    (0x20, 0x07),
    (0x21, 0x09),
    (0x22, 0x0a),
    (0x23, 0x0b),
    (0x24, 0x0d),
    (0x25, 0x0e),
    (0x26, 0x0f),
    (0x27, 0x33),
    (0x28, 0x34),
    (0x29, 0x35),
    (0x2a, 0xe1),
    (0x2b, 0x31),
    (0x2c, 0x1d),
    (0x2d, 0x1b),
    (0x2e, 0x06),
    (0x2f, 0x19),
    (0x30, 0x05),
    (0x31, 0x11),
    (0x32, 0x10),
    (0x33, 0x36),
    (0x34, 0x37),
    (0x35, 0x38),
    (0x36, 0xe5),
    (0x37, 0x55),
    (0x38, 0xe2),
    (0x39, 0x2c),
    (0x3a, 0x39),
    (0x3b, 0x3a),
    (0x3c, 0x3b),
    (0x3d, 0x3c),
    (0x3e, 0x3d),
    (0x3f, 0x3e),
    (0x40, 0x3f),
    (0x41, 0x40),
    (0x42, 0x41),
    (0x43, 0x42),
    (0x44, 0x43),
    (0x45, 0x53),
    (0x46, 0x47),
    (0x47, 0x5f),
    (0x48, 0x60),
    (0x49, 0x61),
    (0x4a, 0x56),
    (0x4b, 0x5c),
    (0x4c, 0x5d),
    (0x4d, 0x5e),
    (0x4e, 0x57),
    (0x4f, 0x59),
    (0x50, 0x5a),
    (0x51, 0x5b),
    (0x52, 0x62),
    (0x53, 0x63),
    (0x56, 0x64),
    (0x57, 0x44),
    (0x58, 0x45),
    (0x64, 0x68),
    (0x65, 0x69),
    (0x66, 0x6a),
    (0x67, 0x6b),
    (0x68, 0x6c),
    (0x69, 0x6d),
    (0x6a, 0x6e),
    (0x6b, 0x6f),
    (0x6c, 0x70),
    (0x6d, 0x71),
    (0x6e, 0x72),
    (0x76, 0x73),
    (0x70, 0x88),
    (0x73, 0x87),
    (0x79, 0x8a),
    (0x7b, 0x8b),
    (0x7d, 0x89),
    (0x7e, 0x85),
    (0x11c, 0x58),
    (0x11d, 0xe4),
    (0x135, 0x54),
    (0x137, 0x46),
    (0x138, 0xe6),
    (0x147, 0x4a),
    (0x148, 0x52),
    (0x149, 0x4b),
    (0x14b, 0x50),
    (0x14d, 0x4f),
    (0x14f, 0x4d),
    (0x150, 0x51),
    (0x151, 0x4e),
    (0x152, 0x49),
    (0x153, 0x4c),
    (0x15b, 0xe3),
    (0x15c, 0xe7),
    (0x15d, 0x65),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_coordinates_include_both_edges_and_clamp_dragging() {
        let rect = image_rect(1000, 1000, 1920, 1080).unwrap();
        assert_eq!(
            (rect.left, rect.top, rect.right, rect.bottom),
            (0, 219, 1000, 781)
        );
        assert_eq!(normalized(0, 1000), 0);
        assert_eq!(normalized(999, 1000), 65535);
        assert_eq!(normalized(-100, 1000), 0);
        assert_eq!(normalized(1100, 1000), 65535);
        assert!(image_rect(0, 1000, 1920, 1080).is_none());
    }

    #[test]
    fn physical_keys_distinguish_extended_keys() {
        assert_eq!(key_usage(0, 0x1d << 16), Some(0xe0));
        assert_eq!(key_usage(0, (0x1d << 16) | (1 << 24)), Some(0xe4));
        assert_eq!(key_usage(0, 0x1e << 16), Some(0x04));
        assert_eq!(key_usage(0, (0x1c << 16) | (1 << 24)), Some(0x58));
        assert_eq!(key_usage(VK_PAUSE as usize, 0), Some(0x48));
        assert_eq!(key_usage(0, 0), None);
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
    fn av1_alignment_removes_padding_without_touching_desktop_pixels() {
        let (width, height) = (1920, 1080);
        let stride = width * 4;
        let last_content_byte = (stride * height - 1) as usize;
        let mut frame = BgraFrame {
            sequence: 1,
            width,
            height: height + 2,
            stride,
            pixels: vec![0; (stride * (height + 2)) as usize],
        };
        frame.pixels[last_content_byte] = 123;
        frame.pixels[last_content_byte + 1] = 45;
        assert!(frame.desktop_picture(Codec::Hevc, (width, height)).is_err());
        frame.desktop_picture(Codec::Av1, (width, height)).unwrap();
        assert_eq!(
            (frame.width, frame.height, frame.stride),
            (width, height, stride)
        );
        assert_eq!(frame.pixels.len(), last_content_byte + 1);
        assert_eq!(frame.pixels.last(), Some(&123));

        // Dynamic non-1080p resolution (e.g. 2560x1440 exact and 1366x768 padded to 1408x768).
        let mut qhd = BgraFrame {
            sequence: 2,
            width: 2560,
            height: 1440,
            stride: 2560 * 4,
            pixels: vec![7; (2560 * 4 * 1440) as usize],
        };
        qhd.desktop_picture(Codec::H264, (2560, 1440)).unwrap();
        let mut padded_av1 = BgraFrame {
            sequence: 3,
            width: 1408,
            height: 768,
            stride: 1408 * 4,
            pixels: vec![9; (1408 * 4 * 768) as usize],
        };
        padded_av1.desktop_picture(Codec::Av1, (1366, 768)).unwrap();
        assert_eq!(
            (padded_av1.width, padded_av1.height, padded_av1.stride),
            (1366, 768, 1408 * 4)
        );
    }

    #[test]
    fn window_input_queue_overflow_stops_window() {
        let (events, _receiver) = channel(4);
        let state = WindowState {
            shared: Arc::new(Shared {
                image: Mutex::new(ImageSlot::default()),
                stop: CancellationToken::new(),
                closed: CancellationToken::new(),
                playback: PlaybackStatus::default(),
            }),
            events,
            title: Vec::new(),
            waiting_title: Vec::new(),
            generation: Cell::new(3),
            tracking_mouse: Cell::new(false),
            input: RefCell::default(),
            windowed: Cell::new(None),
            codec: None,
            bar_pressed: Cell::new(None),
            bar_hovered: Cell::new(None),
            error: RefCell::new(None),
        };
        for _ in 0..5 {
            state.emit(ViewerEvent::Wheel { delta: 120 });
        }
        assert!(state.shared.stop.is_cancelled());
        assert!(state.error.borrow().is_some());
    }
}

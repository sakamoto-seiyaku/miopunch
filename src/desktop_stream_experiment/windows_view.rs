//! A dedicated Win32 experiment window. BGRA is a presentation/readback boundary,
//! not evidence of hardware decoding; the decoder must establish that separately.
use std::{
    cell::{Cell, RefCell},
    collections::BTreeSet,
    io,
    mem::size_of,
    ptr::{null, null_mut},
    sync::{Arc, Mutex, mpsc},
    thread::{self, JoinHandle},
};

use tokio::{
    sync::mpsc::{Receiver, Sender, channel},
    time::Instant,
};
use tokio_util::sync::CancellationToken;
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLACK_BRUSH, BeginPaint, DIB_RGB_COLORS, EndPaint,
        FillRect, GDI_ERROR, GdiFlush, GetStockObject, HALFTONE, InvalidateRect, PAINTSTRUCT,
        SRCCOPY, ScreenToClient, SetBrushOrgEx, SetStretchBltMode, StretchDIBits,
    },
    System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentThreadId},
    UI::{
        Controls::WM_MOUSELEAVE,
        Input::KeyboardAndMouse::{
            GetFocus, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_PAUSE, VK_SNAPSHOT,
        },
        WindowsAndMessaging::{
            CREATESTRUCTW, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW,
            DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetClientRect, GetCursorPos,
            GetMessageW, GetWindowLongPtrW, IDC_ARROW, KillTimer, LoadCursorW, MSG, PostMessageW,
            PostQuitMessage, RegisterClassW, SW_SHOW, SetTimer, SetWindowLongPtrW, SetWindowTextW,
            ShowWindow, UnregisterClassW, WM_APP, WM_CANCELMODE, WM_CAPTURECHANGED, WM_CLOSE,
            WM_DESTROY, WM_ENTERMENULOOP, WM_ENTERSIZEMOVE, WM_ERASEBKGND, WM_KEYDOWN, WM_KEYUP,
            WM_KILLFOCUS, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEMOVE,
            WM_MOUSEWHEEL, WM_NCCREATE, WM_NCDESTROY, WM_PAINT, WM_RBUTTONDOWN, WM_RBUTTONUP,
            WM_SIZE, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER, WNDCLASSW, WS_OVERLAPPEDWINDOW,
        },
    },
};

use super::{
    Codec, DESKTOP_SIZE, MouseButton, PlaybackStatus, ViewerEvent,
    presentation::Presentation,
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

    fn desktop_picture(&mut self, codec: Codec) -> io::Result<()> {
        self.validate()?;
        let (width, height) = DESKTOP_SIZE;
        match (codec, self.width, self.height) {
            (_, w, h) if (w, h) == (width, height) => Ok(()),
            // AMD AMF can code 1080p AV1 content with two extra rows at the
            // bottom. Present and address only the original desktop pixels.
            (Codec::Av1, w, h) if (w, h) == (width, height + 2) => {
                self.pixels.truncate(self.stride as usize * height as usize);
                self.height = height;
                Ok(())
            }
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "decoded picture does not match the experimental desktop resolution",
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

impl ViewerWindow {
    pub fn spawn(
        title: &str,
        playback: PlaybackStatus,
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
                run_window(state, events, title, waiting_title, started)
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

    /// Supersedes any unpainted frame; it never queues one UI message per frame.
    pub fn present(
        &self,
        generation: u64,
        codec: Codec,
        mut frame: BgraFrame,
        decode_started: std::time::Instant,
    ) -> io::Result<()> {
        frame.desktop_picture(codec)?;
        if self.shared.stop.is_cancelled() || self.shared.closed.is_cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "viewer window is closed",
            ));
        }
        let mut slot = self.shared.image.lock().unwrap();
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

    pub fn start_paint_trace(&self, watch_started: Instant) {
        self.shared.image.lock().unwrap().paint_trace = Some((watch_started, Timeline::new()));
    }

    pub fn presented_sequence(&self, generation: u64) -> Option<u64> {
        let slot = self.shared.image.lock().unwrap();
        let presentation = &slot.presentation;
        if !presentation.accepts_input(generation) {
            return None;
        }
        presentation.shown.as_ref().map(|picture| picture.frame.sequence)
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

    pub fn close(&self) {
        self.shared.stop.cancel();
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

impl Drop for ViewerWindow {
    fn drop(&mut self) {
        self.close();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct WindowState {
    shared: Arc<Shared>,
    events: Sender<WindowEvent>,
    title: Vec<u16>,
    waiting_title: Vec<u16>,
    generation: Cell<u64>,
    tracking_mouse: Cell<bool>,
    keys: RefCell<BTreeSet<u16>>,
    buttons: Cell<u8>,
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

    fn release(&self) {
        let keys = std::mem::take(&mut *self.keys.borrow_mut());
        for usage in keys {
            self.emit(ViewerEvent::Key { usage, down: false });
        }
        self.release_buttons();
    }

    fn release_buttons(&self) {
        let held = self.buttons.replace(0);
        for (mask, button) in [
            (1, MouseButton::Left),
            (2, MouseButton::Middle),
            (4, MouseButton::Right),
        ] {
            if held & mask != 0 {
                self.emit(ViewerEvent::Button {
                    button,
                    down: false,
                });
            }
        }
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
        if unsafe { GetFocus() } != window {
            return None;
        }
        self.viewport(window).filter(|rect| {
            point.x >= rect.left
                && point.x < rect.right
                && point.y >= rect.top
                && point.y < rect.bottom
        })
    }

    fn cursor_in_image(&self, window: HWND) -> bool {
        let mut point = POINT::default();
        (unsafe { GetCursorPos(&mut point) != 0 && ScreenToClient(window, &mut point) != 0 })
            && self.image_point(window, point).is_some()
    }

    fn pointer(&self, window: HWND, point: POINT) -> bool {
        let Some(rect) = self.image_point(window, point) else {
            self.release();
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
        if let (Some(frame), Some(rect)) = (frame, viewport) {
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
        unsafe {
            EndPaint(window, &paint);
        }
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
            self.emit(ViewerEvent::Presented { sequence });
        }
    }
}

fn run_window(
    shared: Arc<Shared>,
    events: Sender<WindowEvent>,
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
        keys: RefCell::new(BTreeSet::new()),
        buttons: Cell::new(0),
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
    match message {
        WM_TIMER => {
            if state.shared.stop.is_cancelled() {
                unsafe {
                    DestroyWindow(window);
                }
            }
            return 0;
        }
        WM_STREAM_IMAGE => {
            let generation = {
                let mut image = state.shared.image.lock().unwrap();
                image.notified = false;
                image.presentation.generation
            };
            if state.generation.replace(generation) != generation {
                state.keys.borrow_mut().clear();
                state.buttons.set(0);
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
        WM_KILLFOCUS | WM_CANCELMODE | WM_ENTERMENULOOP | WM_ENTERSIZEMOVE => {
            state.release();
            return 0;
        }
        WM_CAPTURECHANGED => {
            state.release_buttons();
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
            state.release();
            return 0;
        }
        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_MBUTTONDOWN | WM_MBUTTONUP | WM_RBUTTONDOWN
        | WM_RBUTTONUP => {
            let down = matches!(message, WM_LBUTTONDOWN | WM_MBUTTONDOWN | WM_RBUTTONDOWN);
            let (mask, button) = match message {
                WM_LBUTTONDOWN | WM_LBUTTONUP => (1, MouseButton::Left),
                WM_MBUTTONDOWN | WM_MBUTTONUP => (2, MouseButton::Middle),
                _ => (4, MouseButton::Right),
            };
            if down {
                if state.pointer(window, client_point(lparam)) {
                    state.buttons.set(state.buttons.get() | mask);
                    state.emit(ViewerEvent::Button { button, down });
                }
            } else if state.buttons.get() & mask != 0 && state.pointer(window, client_point(lparam))
            {
                state.buttons.set(state.buttons.get() & !mask);
                state.emit(ViewerEvent::Button { button, down });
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
            if state.cursor_in_image(window)
                && let Some(usage) = key_usage(wparam, lparam)
            {
                let down = matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN);
                if down && lparam & (1 << 30) != 0 {
                    // Forward repeat only for a key pressed in this focused
                    // epoch, never for a key held across a release boundary.
                    if state.keys.borrow().contains(&usage) {
                        state.emit(ViewerEvent::Key { usage, down });
                    }
                    return 0;
                }
                if wparam == VK_PAUSE as usize {
                    // Pause has no ordinary break sequence on Windows.
                    if down {
                        state.emit(ViewerEvent::Key { usage, down: true });
                        state.emit(ViewerEvent::Key { usage, down: false });
                    }
                    return 0;
                }
                let changed = if down {
                    state.keys.borrow_mut().insert(usage)
                } else {
                    state.keys.borrow_mut().remove(&usage)
                };
                if changed {
                    state.emit(ViewerEvent::Key { usage, down });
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
            state.shared.image.lock().unwrap().window = 0;
            state.release();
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
    fn av1_alignment_removes_two_rows_without_touching_desktop_pixels() {
        let (width, height) = DESKTOP_SIZE;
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
        assert!(frame.desktop_picture(Codec::Hevc).is_err());
        frame.desktop_picture(Codec::Av1).unwrap();
        assert_eq!(
            (frame.width, frame.height, frame.stride),
            (width, height, stride)
        );
        assert_eq!(frame.pixels.len(), last_content_byte + 1);
        assert_eq!(frame.pixels.last(), Some(&123));
    }

    #[tokio::test]
    async fn focus_release_emits_each_hold_once_and_overflow_stops_window() {
        let (events, mut receiver) = channel(4);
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
            keys: RefCell::new(BTreeSet::from([0x04, 0xe0])),
            buttons: Cell::new(1),
            error: RefCell::new(None),
        };
        state.release();
        assert_eq!(
            receiver
                .recv()
                .await
                .map(|event| (event.generation, event.event)),
            Some((
                3,
                ViewerEvent::Key {
                    usage: 0x04,
                    down: false
                }
            ))
        );
        assert_eq!(
            receiver.recv().await.map(|event| event.event),
            Some(ViewerEvent::Key {
                usage: 0xe0,
                down: false
            })
        );
        assert_eq!(
            receiver.recv().await.map(|event| event.event),
            Some(ViewerEvent::Button {
                button: MouseButton::Left,
                down: false
            })
        );
        state.release();
        assert!(receiver.try_recv().is_err());
        for _ in 0..5 {
            state.emit(ViewerEvent::Wheel { delta: 120 });
        }
        assert!(state.shared.stop.is_cancelled());
        assert!(state.error.borrow().is_some());
    }
}

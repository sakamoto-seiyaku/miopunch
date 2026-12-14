//! F60 for an interactive Xorg seat. Wayland discovery is not a portal grant.
use crate::{
    desktop_input::{
        Button, DesktopInputEndReason as End, Input, PhysicalKey, Point, Rect, leaving_edge,
        valid_monitors,
    },
    linux_desktop_session::{self as session, Library, SessionKind},
    native_desktop_input::{
        Capture, CaptureQueue, DesktopHost, FocusStop, HeldInput, PendingReleaseQueue,
        can_route_presses, force_return,
    },
};
use std::{
    ffi::{c_char, c_int, c_long, c_uint, c_ulong, c_void},
    io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    ptr,
    sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard},
    thread,
    time::{Duration, Instant},
};

#[derive(Debug, serde::Serialize)]
pub struct InputSupport {
    pub session: SessionKind,
    pub input_capture_portal: bool,
    pub remote_desktop_portal: bool,
    pub monitors: Vec<Rect>,
    pub reason: Option<String>,
}

fn unavailable(kind: SessionKind, capture: bool, remote: bool) -> Option<&'static str> {
    match kind {
        SessionKind::Headless => Some("无图形会话，无法接力键鼠"),
        SessionKind::Wayland if !capture || !remote => {
            Some("Wayland 缺少 InputCapture 或 RemoteDesktop 门户，无法接力键鼠")
        }
        SessionKind::Wayland => Some("Wayland 未获门户会话授权，无法确认全局光标和回边"),
        SessionKind::X11 => None,
    }
}

pub fn probe() -> InputSupport {
    let desktop = session::probe();
    let portal = |name: &str| desktop.portals.get(name).copied().unwrap_or(false);
    let capture = portal("InputCapture");
    let remote = portal("RemoteDesktop");
    let result = match unavailable(desktop.kind, capture, remote) {
        Some(reason) => Err(io::Error::other(reason)),
        None => X11::open().and_then(|mut x| x.monitors()),
    };
    InputSupport {
        session: desktop.kind,
        input_capture_portal: capture,
        remote_desktop_portal: remote,
        reason: result.as_ref().err().map(ToString::to_string),
        monitors: result.unwrap_or_default(),
    }
}

// Linux evdev XKB keycodes. Values here are physical evdev codes, not keysyms.
// Index by USB keyboard page usage, leaving holes for unsupported keys.
const EVDEV: &[u8] = &[
    0, 0, 0, 0, 30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50, 49, 24, 25, 16, 19, 31, 20, 22,
    47, 17, 45, 21, 44, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 28, 1, 14, 15, 57, 12, 13, 26, 27, 43, 0,
    39, 40, 41, 51, 52, 53, 58, 59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 87, 88, 99, 70, 119, 110,
    102, 104, 111, 107, 109, 106, 105, 108, 103, 69, 98, 55, 74, 78, 96, 79, 80, 81, 75, 76, 77,
    71, 72, 73, 82, 83, 86, 127, 116, 117, 183, 184, 185, 186, 187, 188, 189, 190, 191, 192, 193,
    194,
];
const MODIFIERS: [u8; 8] = [29, 42, 56, 125, 97, 54, 100, 126];

pub fn hid_to_x11(usage: u16) -> Option<u8> {
    let code = match usage {
        0xe0..=0xe7 => MODIFIERS[usize::from(usage - 0xe0)],
        _ => *EVDEV.get(usize::from(usage))?,
    };
    (code != 0).then_some(code + 8)
}

fn dispatch_stream_key(
    usage: u16,
    down: bool,
    inject: impl FnOnce(Input, u8) -> io::Result<()>,
) -> io::Result<()> {
    let Some(code) = hid_to_x11(usage) else {
        return Ok(());
    };
    inject(
        Input::Key {
            key: PhysicalKey { page: 7, usage },
            down,
        },
        code,
    )
}

fn physical(code: u32) -> Option<PhysicalKey> {
    let evdev = u8::try_from(code.checked_sub(8)?).ok()?;
    if evdev == 0 {
        return None;
    }
    let usage = EVDEV
        .iter()
        .position(|&n| n == evdev)
        .or_else(|| MODIFIERS.iter().position(|&n| n == evdev).map(|i| i + 0xe0))?;
    Some(PhysicalKey {
        page: 7,
        usage: usage as u16,
    })
}

const BUTTONS: [(u32, Button); 5] = [
    (1, Button::Left),
    (2, Button::Middle),
    (3, Button::Right),
    (8, Button::Back),
    (9, Button::Forward),
];
pub(crate) const X11_WHEEL_BATCH_TICKS: i32 = 32;

fn discrete(kind: i32, code: u32) -> Option<Input> {
    match kind {
        2 | 3 => Some(Input::Key {
            key: physical(code)?,
            down: kind == 2,
        }),
        4 if (4..=7).contains(&code) => Some(Input::Wheel {
            horizontal: code >= 6,
            delta: if matches!(code, 4 | 7) { 120 } else { -120 },
        }),
        4 | 5 => Some(Input::Button {
            button: BUTTONS.iter().find(|(n, _)| *n == code)?.1,
            down: kind == 4,
        }),
        _ => None,
    }
}

fn record(held: &mut HeldInput, input: Input) {
    match input {
        Input::Button { button, down } => {
            if down {
                held.buttons.insert(button);
            } else {
                held.buttons.remove(&button);
            }
        }
        Input::Key { key, down } => {
            if down {
                held.keys.insert(key);
            } else {
                held.keys.remove(&key);
            }
        }
        _ => {}
    }
}

// All XTEST owners in this process address the same Xorg seat. Transfer
// responsibility for an up under the admission lock, never to a route task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Release {
    Input(Input),
    Wheel(c_uint),
}

#[derive(Default)]
struct Cleanup {
    pending: PendingReleaseQueue<Release>,
    started: bool,
    disconnected: bool,
}

static CLEANUP: LazyLock<Mutex<Cleanup>> = LazyLock::new(Default::default);
static WAKE: Condvar = Condvar::new();

impl Cleanup {
    fn lock() -> MutexGuard<'static, Self> {
        CLEANUP.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn ready(&self) -> io::Result<()> {
        if self.disconnected {
            return Err(io::Error::other("X11 显示服务不可用"));
        }
        if !self.pending.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "等待 X11 释放按键",
            ));
        }
        Ok(())
    }

    fn transfer(&mut self, held: &mut HeldInput, mut inject: impl FnMut(Input) -> io::Result<()>) {
        for event in HeldInput::default().releases(&held.keys, &held.buttons) {
            self.pending
                .release_or_queue(Release::Input(event), |_| inject(event));
            // The up either succeeded or now belongs to the seat queue.
            record(held, event);
        }
        if !self.pending.is_empty() {
            WAKE.notify_one();
        }
    }

    fn failed(&mut self, up: Release) {
        self.pending.release_or_queue(up, |_| Err(()));
        WAKE.notify_one();
    }

    fn run() {
        loop {
            let mut seat = Self::lock();
            while seat.pending.is_empty() {
                seat = WAKE.wait(seat).unwrap_or_else(|e| e.into_inner());
            }
            drop(seat);
            // Open outside the admission lock. A stream injector may already
            // have closed its own display by the time the worker wakes.
            let display = X11::connect();
            let mut seat = Self::lock();
            match display {
                Ok(x) => {
                    seat.disconnected = false;
                    let done = seat.pending.flush_in_order(|up| match up {
                        Release::Input(input) => x.send(input),
                        Release::Wheel(code) => x.wheel_button(code, false).map(|()| x.sync()),
                    });
                    drop(seat);
                    if done {
                        continue;
                    }
                }
                Err(error) => {
                    if !seat.disconnected {
                        tracing::error!(%error, "X11 input release disconnected");
                    }
                    seat.disconnected = true;
                    drop(seat);
                }
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}

type Display = *mut c_void;
type Window = c_ulong;
type Fake = unsafe extern "C" fn(Display, c_uint, c_int, c_ulong) -> c_int;

// Common prefix of XKeyEvent and XButtonEvent. XEvent reserves 24 longs.
#[repr(C)]
struct Event {
    kind: c_int,
    serial: c_ulong,
    synthetic: c_int,
    display: Display,
    window: Window,
    root: Window,
    subwindow: Window,
    time: c_ulong,
    xy: [c_int; 4],
    state: c_uint,
    code: c_uint,
}

#[repr(C)]
struct Monitor {
    name: c_ulong,
    primary: c_int,
    automatic: c_int,
    count: c_int,
    x: c_int,
    y: c_int,
    width: c_int,
    height: c_int,
    mm: [c_int; 2],
    outputs: *mut c_ulong,
}

macro_rules! symbol {
    ($lib:expr, $name:literal, $ty:ty) => {{
        let p = $lib
            .symbol($name)
            .ok_or_else(|| io::Error::other(format!("缺少 X11 符号 {:?}", $name)))?;
        // SAFETY: signatures below match Xlib, XInput2, Xrandr and XTest headers.
        // The owning connection keeps the libraries loaded through XCloseDisplay.
        unsafe { std::mem::transmute::<*mut c_void, $ty>(p) }
    }};
}

fn library(name: &str) -> io::Result<Library> {
    Library::open(name).ok_or_else(|| io::Error::other(format!("缺少 {name}，无法使用 X11 桌面")))
}

struct Screen {
    x: Library,
    d: Display,
    root: Window,
    close: unsafe extern "C" fn(Display) -> c_int,
}

impl Screen {
    fn open() -> io::Result<Self> {
        if session::session_kind() != SessionKind::X11 {
            return Err(io::Error::other("需要原生 X11 图形会话"));
        }
        let x = library("libX11.so.6")?;
        let init = symbol!(x, c"XInitThreads", unsafe extern "C" fn() -> c_int);
        let open = symbol!(
            x,
            c"XOpenDisplay",
            unsafe extern "C" fn(*const c_char) -> Display
        );
        let root = symbol!(
            x,
            c"XDefaultRootWindow",
            unsafe extern "C" fn(Display) -> Window
        );
        let close = symbol!(x, c"XCloseDisplay", unsafe extern "C" fn(Display) -> c_int);
        if unsafe { init() } == 0 {
            return Err(io::Error::other("X11 多线程初始化失败"));
        }
        let d = unsafe { open(ptr::null()) };
        if d.is_null() {
            return Err(io::Error::other(
                "无法连接 X11 显示服务，请检查 DISPLAY 和访问权限",
            ));
        }
        Ok(Self {
            x,
            d,
            root: unsafe { root(d) },
            close,
        })
    }

    fn watch_root(&self) -> io::Result<c_int> {
        let fd = symbol!(
            self.x,
            c"XConnectionNumber",
            unsafe extern "C" fn(Display) -> c_int
        );
        let select = symbol!(
            self.x,
            c"XSelectInput",
            unsafe extern "C" fn(Display, Window, c_long) -> c_int
        );
        // StructureNotifyMask on the root reports framebuffer resizes.
        unsafe {
            select(self.d, self.root, 1 << 17);
            Ok(fd(self.d))
        }
    }

    fn dimensions(&self) -> io::Result<(u32, u32)> {
        let geometry = symbol!(
            self.x,
            c"XGetGeometry",
            unsafe extern "C" fn(
                Display,
                Window,
                *mut Window,
                *mut i32,
                *mut i32,
                *mut u32,
                *mut u32,
                *mut u32,
                *mut u32,
            ) -> i32
        );
        let (mut root, mut x, mut y, mut w, mut h, mut border, mut depth) = (0, 0, 0, 0, 0, 0, 0);
        if unsafe {
            geometry(
                self.d,
                self.root,
                &mut root,
                &mut x,
                &mut y,
                &mut w,
                &mut h,
                &mut border,
                &mut depth,
            )
        } == 0
            || w < 2
            || h < 2
        {
            return Err(io::Error::other("无法读取 X11 桌面尺寸"));
        }
        Ok((w, h))
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        unsafe {
            (self.close)(self.d);
        }
    }
}

pub(crate) fn screen_size() -> io::Result<(u32, u32)> {
    Screen::open()?.dimensions()
}

/// One display for a stream's lifetime. Dropping the future interrupts poll;
/// the owning thread closes the display without blocking a Tokio worker.
pub(crate) async fn screen_size_changed(initial: (u32, u32)) -> io::Result<(u32, u32)> {
    struct Cancel(Arc<Wake>);
    impl Drop for Cancel {
        fn drop(&mut self) {
            self.0.signal();
        }
    }
    let wake = Arc::new(Wake::new()?);
    let _cancel = Cancel(wake.clone());
    tokio::task::spawn_blocking(move || {
        let screen = Screen::open()?;
        let fd = screen.watch_root()?;
        let pending = symbol!(screen.x, c"XPending", unsafe extern "C" fn(Display) -> i32);
        let next = symbol!(
            screen.x,
            c"XNextEvent",
            unsafe extern "C" fn(Display, *mut c_long) -> i32
        );
        loop {
            let current = screen.dimensions()?;
            if current != initial {
                return Ok(current);
            }
            let timeout = if unsafe { pending(screen.d) } == 0 {
                -1
            } else {
                0
            };
            if wake.wait(fd, timeout)? {
                return Err(io::ErrorKind::Interrupted.into());
            }
            for _ in 0..128 {
                if unsafe { pending(screen.d) } == 0 {
                    break;
                }
                let mut storage = [0 as c_long; 24];
                unsafe {
                    next(screen.d, storage.as_mut_ptr());
                }
            }
        }
    })
    .await
    .map_err(io::Error::other)?
}

pub(crate) struct X11 {
    // Drop the display before unloading extensions with registered close hooks.
    screen: Screen,
    _xi: Library,
    _test: Library,
    randr: Option<Library>,
    key: Fake,
    button: Fake,
    relative: unsafe extern "C" fn(Display, i32, i32, c_ulong) -> i32,
    warp: unsafe extern "C" fn(Display, Window, Window, i32, i32, u32, u32, i32, i32) -> i32,
    query: unsafe extern "C" fn(
        Display,
        Window,
        *mut Window,
        *mut Window,
        *mut i32,
        *mut i32,
        *mut i32,
        *mut i32,
        *mut u32,
    ) -> i32,
    keymap: unsafe extern "C" fn(Display, *mut c_char) -> c_int,
    grab_pointer:
        unsafe extern "C" fn(Display, Window, i32, u32, i32, i32, Window, c_ulong, c_ulong) -> i32,
    grab_keyboard: unsafe extern "C" fn(Display, Window, i32, i32, i32, c_ulong) -> i32,
    ungrab_pointer: unsafe extern "C" fn(Display, c_ulong) -> i32,
    ungrab_keyboard: unsafe extern "C" fn(Display, c_ulong) -> i32,
    sync: unsafe extern "C" fn(Display, i32) -> i32,
    pending: unsafe extern "C" fn(Display) -> i32,
    next: unsafe extern "C" fn(Display, *mut c_long) -> i32,
    pressed: HeldInput,
    grabbed: bool,
}

// SAFETY: one private Display per owner, XInitThreads succeeded. All calls
// (including drop) require exclusive ownership or the seat mutex.
unsafe impl Send for X11 {}

impl X11 {
    pub(crate) fn open() -> io::Result<Self> {
        let x = Self::connect()?;
        let mut seat = Cleanup::lock();
        if !seat.started {
            thread::Builder::new()
                .name("miocube-x11-release".into())
                .spawn(Cleanup::run)?;
            seat.started = true;
        }
        seat.ready()?;
        Ok(x)
    }

    fn connect() -> io::Result<Self> {
        if session::session_kind() != SessionKind::X11 {
            return Err(io::Error::other(
                probe().reason.unwrap_or_else(|| "需要 X11 会话".into()),
            ));
        }
        let xi = library("libXi.so.6")?;
        let test = library("libXtst.so.6")?;
        let randr = Library::open("libXrandr.so.2");
        let screen = Screen::open()?;
        let x = &screen.x;
        let version = symbol!(
            xi,
            c"XIQueryVersion",
            unsafe extern "C" fn(Display, *mut i32, *mut i32) -> i32
        );
        let xtest = symbol!(
            test,
            c"XTestQueryExtension",
            unsafe extern "C" fn(Display, *mut i32, *mut i32, *mut i32, *mut i32) -> i32
        );
        let (mut major, mut minor, mut event, mut error) = (2, 0, 0, 0);
        if unsafe { version(screen.d, &mut major, &mut minor) } != 0
            || major < 2
            || unsafe { xtest(screen.d, &mut event, &mut error, &mut major, &mut minor) } == 0
        {
            return Err(io::Error::other("X11 缺少 XInput2 或 XTEST 扩展"));
        }
        Ok(Self {
            key: symbol!(test, c"XTestFakeKeyEvent", Fake),
            button: symbol!(test, c"XTestFakeButtonEvent", Fake),
            relative: symbol!(
                test,
                c"XTestFakeRelativeMotionEvent",
                unsafe extern "C" fn(Display, i32, i32, c_ulong) -> i32
            ),
            warp: symbol!(
                x,
                c"XWarpPointer",
                unsafe extern "C" fn(Display, Window, Window, i32, i32, u32, u32, i32, i32) -> i32
            ),
            query: symbol!(
                x,
                c"XQueryPointer",
                unsafe extern "C" fn(
                    Display,
                    Window,
                    *mut Window,
                    *mut Window,
                    *mut i32,
                    *mut i32,
                    *mut i32,
                    *mut i32,
                    *mut u32,
                ) -> i32
            ),
            keymap: symbol!(
                x,
                c"XQueryKeymap",
                unsafe extern "C" fn(Display, *mut c_char) -> c_int
            ),
            grab_pointer: symbol!(
                x,
                c"XGrabPointer",
                unsafe extern "C" fn(
                    Display,
                    Window,
                    i32,
                    u32,
                    i32,
                    i32,
                    Window,
                    c_ulong,
                    c_ulong,
                ) -> i32
            ),
            grab_keyboard: symbol!(
                x,
                c"XGrabKeyboard",
                unsafe extern "C" fn(Display, Window, i32, i32, i32, c_ulong) -> i32
            ),
            ungrab_pointer: symbol!(
                x,
                c"XUngrabPointer",
                unsafe extern "C" fn(Display, c_ulong) -> i32
            ),
            ungrab_keyboard: symbol!(
                x,
                c"XUngrabKeyboard",
                unsafe extern "C" fn(Display, c_ulong) -> i32
            ),
            sync: symbol!(x, c"XSync", unsafe extern "C" fn(Display, i32) -> i32),
            pending: symbol!(x, c"XPending", unsafe extern "C" fn(Display) -> i32),
            next: symbol!(
                x,
                c"XNextEvent",
                unsafe extern "C" fn(Display, *mut c_long) -> i32
            ),
            screen,
            _xi: xi,
            _test: test,
            randr,
            pressed: HeldInput::default(),
            grabbed: false,
        })
    }

    fn monitors(&mut self) -> io::Result<Vec<Rect>> {
        let (w, h) = self.screen.dimensions()?;
        let single = vec![Rect::new(0, 0, w as i32, h as i32)];
        let Some(r) = &self.randr else {
            return Ok(single);
        };
        let version = symbol!(
            r,
            c"XRRQueryVersion",
            unsafe extern "C" fn(Display, *mut i32, *mut i32) -> i32
        );
        let (mut major, mut minor) = (0, 0);
        if unsafe { version(self.screen.d, &mut major, &mut minor) } == 0 || (major, minor) < (1, 5)
        {
            return Ok(single);
        }
        let get = symbol!(
            r,
            c"XRRGetMonitors",
            unsafe extern "C" fn(Display, Window, i32, *mut i32) -> *mut Monitor
        );
        let free = symbol!(r, c"XRRFreeMonitors", unsafe extern "C" fn(*mut Monitor));
        let mut count = 0;
        let p = unsafe { get(self.screen.d, self.screen.root, 1, &mut count) };
        if p.is_null() {
            return Ok(single);
        }
        let mut monitors = Vec::new();
        if (1..=16).contains(&count) {
            for m in unsafe { std::slice::from_raw_parts(p, count as usize) } {
                let rect = Rect::new(
                    m.x,
                    m.y,
                    m.x.saturating_add(m.width),
                    m.y.saturating_add(m.height),
                );
                if !monitors.contains(&rect) {
                    monitors.push(rect);
                }
            }
        }
        unsafe {
            free(p);
        }
        if !valid_monitors(&monitors) {
            return Err(io::Error::other("X11 显示器布局无效"));
        }
        Ok(monitors)
    }

    fn pointer(&self) -> io::Result<(Point, u32)> {
        let (mut root, mut child, mut x, mut y, mut wx, mut wy, mut mask) = (0, 0, 0, 0, 0, 0, 0);
        if unsafe {
            (self.query)(
                self.screen.d,
                self.screen.root,
                &mut root,
                &mut child,
                &mut x,
                &mut y,
                &mut wx,
                &mut wy,
                &mut mask,
            )
        } == 0
        {
            return Err(io::Error::other("指针已离开当前 X11 屏幕"));
        }
        Ok((Point::new(x, y), mask))
    }

    fn sync(&self) {
        unsafe {
            (self.sync)(self.screen.d, 0);
        }
    }

    pub(crate) fn place(&mut self, p: Point) -> io::Result<()> {
        let seat = Cleanup::lock();
        seat.ready()?;
        if unsafe { (self.warp)(self.screen.d, 0, self.screen.root, 0, 0, 0, 0, p.x, p.y) } == 0 {
            return Err(io::Error::other("X11 指针定位失败"));
        }
        self.sync();
        Ok(())
    }

    fn can_handoff(&self, mask: u32) -> bool {
        let mut keys = [0 as c_char; 32];
        // XQueryKeymap returns all 256 physical keycodes, including keys
        // without an evdev/HID mapping and excluding latched modifier state.
        if unsafe { (self.keymap)(self.screen.d, keys.as_mut_ptr()) } == 0 {
            return false;
        }
        let pressed =
            keys.iter().map(|byte| byte.count_ones()).sum::<u32>() + (mask & 0x1f00).count_ones();
        can_route_presses(pressed as usize, false, false)
    }

    fn grab(&mut self, center: Point) -> io::Result<()> {
        let d = self.screen.d;
        let root = self.screen.root;
        // GrabModeAsync; only request button press/release, sample motion at
        // the center separately so our own warp cannot become another delta.
        unsafe {
            (self.sync)(d, 1);
            if (self.grab_pointer)(d, root, 0, 12, 1, 1, 0, 0, 0) != 0 {
                return Err(io::Error::other("无法抓取鼠标"));
            }
            if (self.grab_keyboard)(d, root, 0, 1, 1, 0) != 0 {
                (self.ungrab_pointer)(d, 0);
                self.sync();
                return Err(io::Error::other("无法抓取键盘"));
            }
        }
        self.grabbed = true;
        // A press can race the first sample and the two server grabs.
        if !self.pointer().is_ok_and(|(_, mask)| self.can_handoff(mask)) {
            let _ = self.release_all();
            return Err(io::ErrorKind::WouldBlock.into());
        }
        if let Err(e) = self.place(center) {
            let _ = self.release_all();
            return Err(e);
        }
        Ok(())
    }

    fn next_input(&mut self) -> Option<Input> {
        let mut storage = [0 as c_long; 24];
        while unsafe { (self.pending)(self.screen.d) } > 0 {
            unsafe {
                (self.next)(self.screen.d, storage.as_mut_ptr());
            }
            // SAFETY: aligned XEvent storage, only inspect the common prefix
            // after checking the event type.
            let kind = unsafe { *storage.as_ptr().cast::<c_int>() };
            if (2..=5).contains(&kind) {
                let e = unsafe { &*storage.as_ptr().cast::<Event>() };
                if e.synthetic == 0
                    && let Some(input) = discrete(kind, e.code)
                {
                    return Some(input);
                }
            }
        }
        None
    }

    pub(crate) fn inject(&mut self, input: Input) -> io::Result<()> {
        if let Input::Wheel { horizontal, delta } = input {
            if delta == 0 {
                return Cleanup::lock().ready();
            }
            let ticks = (i32::from(delta.unsigned_abs()) / 120).clamp(1, X11_WHEEL_BATCH_TICKS);
            return self.inject_wheel_batch(horizontal, ticks * i32::from(delta.signum()));
        }
        self.inject_control(input, |x| x.send(input))
    }

    /// A viewer offers the HID keyboard page, not the host's XKB key table.
    pub(crate) fn inject_stream_key(&mut self, usage: u16, down: bool) -> io::Result<()> {
        dispatch_stream_key(usage, down, |input, code| {
            self.inject_control(input, |x| x.send_keycode(code, down))
        })
    }

    fn inject_control(
        &mut self,
        input: Input,
        send: impl FnOnce(&Self) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut seat = Cleanup::lock();
        seat.ready()?;
        if let Err(error) = send(self) {
            if self.owns_release(input) {
                seat.failed(Release::Input(input));
                record(&mut self.pressed, input);
            }
            return Err(error);
        }
        record(&mut self.pressed, input);
        Ok(())
    }

    pub(crate) fn inject_wheel_batch(&self, horizontal: bool, ticks: i32) -> io::Result<()> {
        debug_assert!(ticks != 0 && ticks.unsigned_abs() <= X11_WHEEL_BATCH_TICKS as u32);
        let mut seat = Cleanup::lock();
        seat.ready()?;
        let code = match (horizontal, ticks > 0) {
            (false, true) => 4,
            (false, false) => 5,
            (true, false) => 6,
            (true, true) => 7,
        };
        let result = (|| {
            for _ in 0..ticks.unsigned_abs() {
                self.wheel_button(code, true)?;
                if let Err(error) = self.wheel_button(code, false) {
                    seat.failed(Release::Wheel(code));
                    return Err(error);
                }
            }
            Ok(())
        })();
        // Keep cleanup fenced until the clicks (including a successful
        // prefix on failure) have reached the server.
        self.sync();
        result
    }

    fn owns_release(&self, input: Input) -> bool {
        match input {
            Input::Key { key, down: false } => self.pressed.keys.contains(&key),
            Input::Button {
                button,
                down: false,
            } => self.pressed.buttons.contains(&button),
            _ => false,
        }
    }

    fn wheel_button(&self, code: c_uint, down: bool) -> io::Result<()> {
        if unsafe { (self.button)(self.screen.d, code, down as i32, 0) } == 0 {
            return Err(io::Error::other("X11 滚轮注入失败"));
        }
        Ok(())
    }

    fn send(&self, input: Input) -> io::Result<()> {
        let d = self.screen.d;
        let ok = match input {
            Input::Motion(p) => unsafe { (self.relative)(d, p.x, p.y, 0) },
            Input::Key { key, down } => {
                let code = hid_to_x11(key.usage)
                    .filter(|_| key.page == 7)
                    .ok_or_else(|| io::Error::other("不支持此 HID 物理键"))?;
                return self.send_keycode(code, down);
            }
            Input::Button { button, down } => {
                let code = BUTTONS
                    .iter()
                    .find(|(_, b)| *b == button)
                    .ok_or_else(|| io::Error::other("不支持此鼠标按键"))?
                    .0;
                unsafe { (self.button)(d, code, down as i32, 0) }
            }
            Input::Wheel { .. } => unreachable!("wheel clicks track their own release"),
        };
        self.finish_send(ok)
    }

    fn send_keycode(&self, code: u8, down: bool) -> io::Result<()> {
        let ok = unsafe { (self.key)(self.screen.d, code.into(), down as i32, 0) };
        self.finish_send(ok)
    }

    fn finish_send(&self, queued: c_int) -> io::Result<()> {
        if queued == 0 {
            return Err(io::Error::other("XTEST 输入注入失败"));
        }
        self.sync();
        Ok(())
    }

    pub(crate) fn release_all(&mut self) -> io::Result<()> {
        if std::mem::take(&mut self.grabbed) {
            unsafe {
                (self.ungrab_keyboard)(self.screen.d, 0);
                (self.ungrab_pointer)(self.screen.d, 0);
                (self.sync)(self.screen.d, 1);
            }
        }
        let mut seat = Cleanup::lock();
        let mut held = std::mem::take(&mut self.pressed);
        seat.transfer(&mut held, |up| self.send(up));
        seat.ready()
    }
}

impl Drop for X11 {
    fn drop(&mut self) {
        let _ = self.release_all();
    }
}

// Only this worker consumes events on its display. XSync(discard) during
// a seat grab, or a cursor query on another thread, cannot steal a wake.
#[repr(C)]
struct XiMask {
    device: c_int,
    length: c_int,
    mask: *mut u8,
}

#[repr(C)]
struct Cookie {
    kind: c_int,
    serial: c_ulong,
    synthetic: c_int,
    display: Display,
    extension: c_int,
    event: c_int,
    cookie: c_uint,
    data: *mut c_void,
}

#[repr(C)]
struct RawMotion {
    kind: c_int,
    serial: c_ulong,
    synthetic: c_int,
    display: Display,
    extension: c_int,
    event: c_int,
    time: c_ulong,
    device: c_int,
    source: c_int,
    detail: c_int,
    flags: c_int,
    mask_len: c_int,
    mask: *const u8,
    values: *const f64,
    raw: *const f64,
}

struct SeatEvents {
    connection: X11,
    fd: c_int,
    opcode: c_int,
    select: unsafe extern "C" fn(Display, Window, *mut XiMask, c_int) -> c_int,
    get: unsafe extern "C" fn(Display, *mut Cookie) -> c_int,
    free: unsafe extern "C" fn(Display, *mut Cookie),
    raw: bool,
}

impl SeatEvents {
    fn open() -> io::Result<Self> {
        let connection = X11::connect()?;
        let screen = &connection.screen;
        let query = symbol!(
            screen.x,
            c"XQueryExtension",
            unsafe extern "C" fn(
                Display,
                *const c_char,
                *mut c_int,
                *mut c_int,
                *mut c_int,
            ) -> c_int
        );
        let (mut opcode, mut first, mut error) = (0, 0, 0);
        if unsafe {
            query(
                screen.d,
                c"XInputExtension".as_ptr(),
                &mut opcode,
                &mut first,
                &mut error,
            )
        } == 0
        {
            return Err(io::Error::other("XInput extension unavailable"));
        }
        let fd = screen.watch_root()?;
        if let Some(randr) = &connection.randr {
            let select = symbol!(
                randr,
                c"XRRSelectInput",
                unsafe extern "C" fn(Display, Window, c_int)
            );
            unsafe {
                select(screen.d, screen.root, 1 | 2 | 4);
            }
        }
        connection.sync();
        Ok(Self {
            fd,
            opcode,
            select: symbol!(
                connection._xi,
                c"XISelectEvents",
                unsafe extern "C" fn(Display, Window, *mut XiMask, c_int) -> c_int
            ),
            get: symbol!(
                screen.x,
                c"XGetEventData",
                unsafe extern "C" fn(Display, *mut Cookie) -> c_int
            ),
            free: symbol!(
                screen.x,
                c"XFreeEventData",
                unsafe extern "C" fn(Display, *mut Cookie)
            ),
            connection,
            raw: false,
        })
    }

    fn listen(&mut self, raw: bool) -> io::Result<()> {
        if raw == self.raw {
            return Ok(());
        }
        // XIAllMasterDevices, XI_RawMotion (bit 17).
        let mut bits = [0, 0, if raw { 2 } else { 0 }];
        let mut mask = XiMask {
            device: 1,
            length: 3,
            mask: bits.as_mut_ptr(),
        };
        let screen = &self.connection.screen;
        if unsafe { (self.select)(screen.d, screen.root, &mut mask, 1) } != 0 {
            return Err(io::Error::other("XInput motion subscription failed"));
        }
        self.connection.sync();
        self.raw = raw;
        Ok(())
    }

    fn drain(&self) -> (Option<Point>, bool) {
        let x = &self.connection;
        let mut motion = None;
        let mut changed = false;
        for _ in 0..128 {
            if unsafe { (x.pending)(x.screen.d) } == 0 {
                break;
            }
            let mut storage = [0 as c_long; 24];
            unsafe {
                (x.next)(x.screen.d, storage.as_mut_ptr());
            }
            // SAFETY: XEvent is 24 longs; only a matching GenericEvent
            // cookie with a successful get can be interpreted as XIRawEvent.
            unsafe {
                let kind = *storage.as_ptr().cast::<c_int>();
                if kind != 35 {
                    changed |= kind == 22 || kind >= 64;
                    continue;
                }
                let cookie = &mut *storage.as_mut_ptr().cast::<Cookie>();
                if cookie.extension != self.opcode
                    || cookie.event != 17
                    || cookie.synthetic != 0
                    || (self.get)(x.screen.d, cookie) == 0
                {
                    continue;
                }
                if self.raw && !cookie.data.is_null() {
                    let event = &*cookie.data.cast::<RawMotion>();
                    if event.mask_len > 0 && !event.mask.is_null() && !event.raw.is_null() {
                        let axes = *event.mask;
                        let mut delta = Point::default();
                        if axes & 1 != 0 {
                            delta.x = direction(*event.raw);
                        }
                        if axes & 2 != 0 {
                            delta.y = direction(*event.raw.add(usize::from(axes & 1)));
                        }
                        if delta != Point::default() {
                            motion = Some(delta);
                        }
                    }
                }
                (self.free)(x.screen.d, cookie);
            }
        }
        (motion, changed)
    }

    fn wait(&self, wake: &Wake, enabled: bool, grabbed: bool) -> io::Result<()> {
        if enabled && unsafe { (self.connection.pending)(self.connection.screen.d) } > 0 {
            return Ok(());
        }
        wake.wait(
            if enabled { self.fd } else { -1 },
            if grabbed { 5 } else { -1 },
        )?;
        Ok(())
    }
}

impl Wake {
    fn wait(&self, display_fd: c_int, timeout: c_int) -> io::Result<bool> {
        let mut fds = [
            libc::pollfd {
                fd: self.0.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: display_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
        if fds
            .iter()
            .any(|fd| fd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0)
        {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if fds[0].revents & libc::POLLIN != 0 {
            let mut value = 0u64;
            unsafe {
                libc::read(fds[0].fd, (&mut value as *mut u64).cast(), 8);
            }
            return Ok(true);
        }
        Ok(false)
    }
}

fn direction(value: f64) -> i32 {
    i32::from(value > 0.0) - i32::from(value < 0.0)
}

struct Wake(OwnedFd);

impl Wake {
    fn new() -> io::Result<Self> {
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    fn signal(&self) {
        let one = 1u64;
        while unsafe { libc::write(self.0.as_raw_fd(), (&one as *const u64).cast(), 8) } < 0 {
            if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break;
            }
        }
    }
}

#[derive(Default)]
struct EdgeTracker(Option<Point>);

impl EdgeTracker {
    fn sample(&mut self, monitors: &[Rect], at: Point, raw: Point) -> Option<Point> {
        let previous = self.0.replace(at)?;
        let movement = at.relative_to(previous);
        // Only a fresh raw report can push through a pinned boundary. Never
        // extrapolate motion from an unchanged cursor on a timer or wake.
        let step = if previous == at {
            raw
        } else {
            Point::new(movement.x.signum(), movement.y.signum())
        };
        let (edge, _, _) = leaving_edge(monitors, at, step)?;
        Some(edge.outward(1))
    }
}

struct Route {
    generation: u64,
    stop: FocusStop,
    // None on the receiving side; never recapture XTEST or warp echoes.
    center: Option<Point>,
    restore: Option<Point>,
    held: HeldInput,
}

struct Seat {
    x: X11,
    stopping: bool,
    enabled: bool,
    route: Option<Route>,
    edge: EdgeTracker,
    monitors: Vec<Rect>,
    checked: Instant,
}

impl Seat {
    fn release(&mut self, reason: Option<End>) {
        if let Some(route) = self.route.take() {
            if let Some(reason) = reason {
                route.stop.end(reason);
            }
            if let Some(point) = route.restore {
                let _ = self.x.place(point);
            }
        }
        let _ = self.x.release_all();
        self.edge = EdgeTracker::default();
    }

    fn sample(
        &mut self,
        queue: &CaptureQueue,
        raw: Option<Point>,
        changed: bool,
    ) -> io::Result<()> {
        if Cleanup::lock().disconnected {
            return Err(io::Error::other("X11 显示服务不可用"));
        }
        if !self.enabled {
            return Ok(());
        }
        if self.route.as_ref().is_some_and(|r| r.stop.is_cancelled()) {
            self.release(None);
            return Ok(());
        }
        if changed || (self.x.grabbed && self.checked.elapsed() >= Duration::from_secs(1)) {
            let monitors = self.x.monitors()?;
            self.checked = Instant::now();
            if self.monitors != monitors {
                self.release(Some(End::DisplayChanged));
                self.monitors = monitors;
                return Ok(());
            }
        }
        let Some(route) = &mut self.route else {
            let Some(raw) = raw else { return Ok(()) };
            let (cursor, mask) = self.x.pointer()?;
            if let Some(delta) = self.edge.sample(&self.monitors, cursor, raw)
                && self.x.can_handoff(mask)
            {
                queue.push(Capture::Motion {
                    cursor,
                    delta,
                    left_held: mask & 0x100 != 0,
                });
            }
            return Ok(());
        };
        let Some(center) = route.center else {
            return Ok(());
        };
        let generation = route.generation;
        let send = |input| {
            queue.push(Capture::Event {
                generation,
                captured_at: Instant::now(),
                input,
            })
        };
        let delta = self.x.pointer()?.0.relative_to(center);
        if delta != Point::default() {
            self.x.place(center)?;
            send(Input::Motion(delta));
        }
        for _ in 0..128 {
            let Some(input) = self.x.next_input() else {
                break;
            };
            record(&mut route.held, input);
            if force_return(input, |key| route.held.keys.contains(&key)) {
                self.release(Some(End::Escape));
                break;
            }
            if !send(input) {
                self.release(Some(End::InputQueueFull));
                break;
            }
        }
        Ok(())
    }
}

pub(crate) struct LinuxInput(Arc<Mutex<Seat>>, Arc<Wake>);

impl LinuxInput {
    pub(crate) fn start(queue: Arc<CaptureQueue>) -> io::Result<Self> {
        let mut x = X11::open()?;
        let monitors = x.monitors()?;
        let seat = Arc::new(Mutex::new(Seat {
            x,
            stopping: false,
            monitors,
            enabled: false,
            route: None,
            edge: EdgeTracker::default(),
            checked: Instant::now(),
        }));
        let weak = Arc::downgrade(&seat);
        let wake = Arc::new(Wake::new()?);
        let signal = wake.clone();
        let mut events = SeatEvents::open()?;
        thread::Builder::new()
            .name("miocube-x11-input".into())
            .spawn(move || {
                while let Some(shared) = weak.upgrade() {
                    let (enabled, grabbed) = {
                        let mut seat = shared.lock().unwrap_or_else(|e| e.into_inner());
                        if seat.stopping {
                            return;
                        }
                        let local = seat.enabled && seat.route.is_none();
                        let resuming = local && !events.raw;
                        if events.listen(local).is_err() {
                            seat.stopping = true;
                            seat.release(Some(End::Disconnected));
                            return;
                        }
                        let (raw, changed) = events.drain();
                        if resuming {
                            seat.edge.0 = seat.x.pointer().ok().map(|p| p.0);
                        }
                        if seat.sample(&queue, raw, changed || resuming).is_err() {
                            seat.release(Some(End::Disconnected));
                        }
                        if local != (seat.enabled && seat.route.is_none()) {
                            continue;
                        }
                        (seat.enabled, seat.x.grabbed)
                    };
                    drop(shared);
                    if events.wait(&signal, enabled, grabbed).is_err() {
                        if let Some(shared) = weak.upgrade() {
                            let mut seat = shared.lock().unwrap_or_else(|e| e.into_inner());
                            seat.stopping = true;
                            seat.release(Some(End::Disconnected));
                        }
                        return;
                    }
                }
            })?;
        Ok(Self(seat, wake))
    }

    fn seat(&self) -> MutexGuard<'_, Seat> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Drop for LinuxInput {
    fn drop(&mut self) {
        self.capture(false);
        self.seat().stopping = true;
        self.1.signal();
    }
}

impl DesktopHost for LinuxInput {
    fn interactive(&self) -> bool {
        let seat = self.seat();
        !seat.stopping && seat.x.pointer().is_ok()
    }
    fn monitors(&self) -> io::Result<Vec<Rect>> {
        self.seat().x.monitors()
    }
    fn monitor_snapshot(&self) -> Arc<[Rect]> {
        self.seat().monitors.clone().into()
    }
    fn cursor(&self) -> io::Result<Point> {
        Ok(self.seat().x.pointer()?.0)
    }

    fn capture(&self, enabled: bool) {
        let mut seat = self.seat();
        seat.enabled = enabled;
        self.1.signal();
        if !enabled {
            seat.release(Some(End::Disabled));
        }
    }

    fn route(&self, generation: u64, stop: FocusStop, dragging: bool) -> bool {
        let mut seat = self.seat();
        if dragging
            || seat.stopping
            || Cleanup::lock().ready().is_err()
            || !seat.enabled
            || seat.route.is_some()
            || stop.is_cancelled()
        {
            return false;
        }
        let Ok((at, mask)) = seat.x.pointer() else {
            return false;
        };
        let Some(m) = seat.monitors.iter().find(|m| m.contains(at)) else {
            return false;
        };
        let center = Point::new((m.left + m.right) / 2, (m.top + m.bottom) / 2);
        if !seat.x.can_handoff(mask) || seat.x.grab(center).is_err() {
            return false;
        }
        self.1.signal();
        seat.route = Some(Route {
            generation,
            stop,
            center: Some(center),
            restore: Some(at),
            held: HeldInput::default(),
        });
        true
    }

    fn held_input(&self) -> (Instant, HeldInput) {
        let seat = self.seat();
        (
            Instant::now(),
            seat.route
                .as_ref()
                .map(|r| r.held.clone())
                .unwrap_or_default(),
        )
    }

    fn receive_route(&self, generation: u64, stop: FocusStop) -> bool {
        let mut seat = self.seat();
        if seat.stopping
            || Cleanup::lock().ready().is_err()
            || !seat.enabled
            || seat.route.is_some()
            || stop.is_cancelled()
        {
            return false;
        }
        self.1.signal();
        seat.route = Some(Route {
            generation,
            stop,
            center: None,
            restore: None,
            held: HeldInput::default(),
        });
        true
    }

    fn resume_local(&self, generation: u64) {
        let mut seat = self.seat();
        if seat
            .route
            .as_ref()
            .is_some_and(|r| r.generation == generation)
        {
            seat.release(None);
            self.1.signal();
        }
    }

    fn place(&self, point: Point) -> io::Result<()> {
        let mut seat = self.seat();
        if let Some(route) = &mut seat.route
            && route.center.is_some()
        {
            route.restore = Some(point);
            return Ok(());
        }
        seat.x.place(point)
    }

    fn inject(&self, event: Input) -> io::Result<()> {
        let mut seat = self.seat();
        if !seat
            .route
            .as_ref()
            .is_some_and(|r| r.center.is_none() && !r.stop.is_cancelled())
        {
            return Err(io::Error::other("键鼠控制已结束"));
        }
        seat.x.inject(event)
    }

    fn inject_motion(&self, delta: Point) -> io::Result<Option<Point>> {
        let seat = self.seat();
        let cleanup = Cleanup::lock();
        cleanup.ready()?;
        if !seat
            .route
            .as_ref()
            .is_some_and(|r| r.center.is_none() && !r.stop.is_cancelled())
        {
            return Err(io::Error::other("键鼠控制已结束"));
        }
        let x = &seat.x;
        if unsafe { (x.relative)(x.screen.d, delta.x, delta.y, 0) } == 0 {
            return Err(io::Error::other("XTEST 输入注入失败"));
        }
        // XQueryPointer is a round trip on the same connection, so it
        // confirms the relative request without an intervening XSync.
        x.pointer().map(|(at, _)| Some(at))
    }

    fn release(&self, event: Input) {
        let mut seat = self.seat();
        if seat.route.as_ref().is_some_and(|r| r.center.is_none())
            && (seat.x.owns_release(event) || matches!(event, Input::Key { down: true, .. }))
        {
            // Successful or queued ups are no longer in pressed. A fenced
            // release still held here transfers in resume_local.
            let _ = seat.x.inject(event);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enable_and_stop_wakes_survive_parking_and_coalesce() -> io::Result<()> {
        let wake = Wake::new()?;
        wake.signal();
        wake.signal();
        assert!(wake.wait(-1, 0)?);
        assert!(!wake.wait(-1, 0)?);
        Ok(())
    }

    #[test]
    fn physical_keys_round_trip() {
        for (usage, code) in [
            (4, 38),
            (0x28, 36),
            (0xe0, 37),
            (0xe4, 105),
            (0xe6, 108),
            (0x58, 104),
            (0x48, 127),
        ] {
            assert_eq!(hid_to_x11(usage), Some(code));
            assert_eq!(physical(code.into()).unwrap().usage, usage);
        }
        assert_eq!(hid_to_x11(0xffff), None);
    }

    #[test]
    fn stream_skips_both_unmapped_edges_and_delivers_the_next_key() -> io::Result<()> {
        let mut delivered = Vec::new();
        for (usage, down) in [(0x87, true), (0x87, false), (4, true), (4, false)] {
            dispatch_stream_key(usage, down, |input, code| {
                delivered.push((input, code));
                Ok(())
            })?;
        }
        let key = PhysicalKey { page: 7, usage: 4 };
        assert_eq!(
            delivered,
            [
                (Input::Key { key, down: true }, 38),
                (Input::Key { key, down: false }, 38),
            ]
        );
        let error =
            dispatch_stream_key(4, true, |_, _| Err(io::Error::other("XTEST 输入注入失败")))
                .unwrap_err();
        assert_eq!(error.to_string(), "XTEST 输入注入失败");
        Ok(())
    }

    #[test]
    fn only_a_fresh_outward_approach_leaves_the_desktop() {
        let monitors = [Rect::new(0, 0, 100, 100), Rect::new(100, 0, 200, 100)];
        let mut edge = EdgeTracker::default();
        for x in [98, 99, 100, 198] {
            assert_eq!(
                edge.sample(&monitors, Point::new(x, 50), Point::default()),
                None
            );
        }
        assert_eq!(
            edge.sample(&monitors, Point::new(199, 50), Point::default()),
            Some(Point::new(1, 0))
        );
        let pinned = Point::new(199, 50);
        assert_eq!(edge.sample(&monitors, pinned, Point::default()), None);
        assert_eq!(edge.sample(&monitors, pinned, Point::new(-1, 0)), None);
        let push = Point::new(1, 0);
        assert_eq!(edge.sample(&monitors, pinned, push), Some(push));
        assert_eq!(edge.sample(&monitors, Point::new(198, 50), push), None);
    }

    #[test]
    fn failed_xtest_ups_fence_all_owners_until_the_suffix_drains() {
        let mut seat = Cleanup::default();
        let mut held = HeldInput::default();
        for (kind, code) in [(2, 38), (2, 37), (2, 37), (3, 38), (4, 1)] {
            record(&mut held, discrete(kind, code).unwrap());
        }
        let button = discrete(5, 1).unwrap();
        let ctrl = discrete(3, 37).unwrap();
        let mut attempts = Vec::new();
        seat.transfer(&mut held, |up| {
            attempts.push(Release::Input(up));
            Err(io::Error::other("XTEST button up"))
        });
        assert_eq!(attempts, [Release::Input(button)]);
        drop(held);
        assert!(seat.ready().is_err());
        seat.failed(Release::Wheel(4));
        assert!(!seat.pending.flush_in_order(|up| {
            attempts.push(up);
            if up == Release::Input(ctrl) {
                Err(())
            } else {
                Ok(())
            }
        }));
        assert!(seat.ready().is_err());
        assert!(seat.pending.flush_in_order(|up| {
            attempts.push(up);
            Ok::<_, ()>(())
        }));
        assert_eq!(
            attempts,
            [
                Release::Input(button),
                Release::Input(button),
                Release::Input(ctrl),
                Release::Input(ctrl),
                Release::Wheel(4)
            ]
        );
        seat.ready().unwrap();
    }

    #[test]
    fn portal_inventory_never_grants_control() {
        assert!(unavailable(SessionKind::Headless, false, false).is_some());
        assert!(unavailable(SessionKind::Wayland, true, true).is_some());
        assert!(unavailable(SessionKind::Wayland, false, true).is_some());
    }
}

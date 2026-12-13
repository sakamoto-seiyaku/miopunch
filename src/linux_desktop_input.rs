//! F60 for an interactive Xorg seat. Wayland discovery is not a portal grant.
use crate::{
    desktop_input::{
        Button, DesktopInputEndReason as End, Input, PhysicalKey, Point, Rect, leaving_edge,
        valid_monitors,
    },
    linux_desktop_session::{self as session, Library, SessionKind},
    native_desktop_input::{Capture, CaptureQueue, DesktopHost, FocusStop, HeldInput},
};
use std::{
    ffi::{c_char, c_int, c_long, c_uint, c_ulong, c_void},
    io, ptr,
    sync::{Arc, Mutex, MutexGuard},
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

fn releases(held: &mut HeldInput) -> impl Iterator<Item = Input> + use<> {
    let held = std::mem::take(held);
    held.buttons
        .into_iter()
        .map(|button| Input::Button {
            button,
            down: false,
        })
        .chain(
            held.keys
                .into_iter()
                .map(|key| Input::Key { key, down: false }),
        )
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
        if unsafe { (self.warp)(self.screen.d, 0, self.screen.root, 0, 0, 0, 0, p.x, p.y) } == 0 {
            return Err(io::Error::other("X11 指针定位失败"));
        }
        self.sync();
        Ok(())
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
        if let Err(e) = self.place(center) {
            self.release_all();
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
        let d = self.screen.d;
        let ok = match input {
            Input::Motion(p) => unsafe { (self.relative)(d, p.x, p.y, 0) },
            Input::Key { key, down } => {
                let code = hid_to_x11(key.usage)
                    .filter(|_| key.page == 7)
                    .ok_or_else(|| io::Error::other("不支持此 HID 物理键"))?;
                unsafe { (self.key)(d, code.into(), down as i32, 0) }
            }
            Input::Button { button, down } => {
                let code = BUTTONS
                    .iter()
                    .find(|(_, b)| *b == button)
                    .ok_or_else(|| io::Error::other("不支持此鼠标按键"))?
                    .0;
                unsafe { (self.button)(d, code, down as i32, 0) }
            }
            Input::Wheel { horizontal, delta } => {
                if delta == 0 {
                    return Ok(());
                }
                let code = match (horizontal, delta > 0) {
                    (false, true) => 4,
                    (false, false) => 5,
                    (true, false) => 6,
                    (true, true) => 7,
                };
                for _ in 0..(delta.unsigned_abs() / 120).clamp(1, 32) {
                    if unsafe { (self.button)(d, code, 1, 0) } == 0
                        || unsafe { (self.button)(d, code, 0, 0) } == 0
                    {
                        return Err(io::Error::other("X11 滚轮注入失败"));
                    }
                }
                1
            }
        };
        if ok == 0 {
            return Err(io::Error::other("XTEST 输入注入失败"));
        }
        record(&mut self.pressed, input);
        self.sync();
        Ok(())
    }

    pub(crate) fn release_all(&mut self) {
        for event in releases(&mut self.pressed) {
            let _ = self.inject(event);
        }
        if std::mem::take(&mut self.grabbed) {
            unsafe {
                (self.ungrab_keyboard)(self.screen.d, 0);
                (self.ungrab_pointer)(self.screen.d, 0);
                (self.sync)(self.screen.d, 1);
            }
        }
    }
}

impl Drop for X11 {
    fn drop(&mut self) {
        self.release_all();
    }
}

#[derive(Default)]
struct EdgeTracker(Option<Point>);

impl EdgeTracker {
    fn sample(&mut self, monitors: &[Rect], at: Point) -> Option<Point> {
        let previous = self.0.replace(at)?;
        let movement = at.relative_to(previous);
        let step = Point::new(movement.x.signum(), movement.y.signum());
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
        self.x.release_all();
        self.edge = EdgeTracker::default();
    }

    fn sample(&mut self, queue: &CaptureQueue) -> io::Result<()> {
        if !self.enabled {
            return Ok(());
        }
        if self.route.as_ref().is_some_and(|r| r.stop.is_cancelled()) {
            self.release(None);
            return Ok(());
        }
        if self.checked.elapsed() >= Duration::from_secs(1) {
            let monitors = self.x.monitors()?;
            self.checked = Instant::now();
            if self.monitors != monitors {
                self.release(Some(End::DisplayChanged));
                self.monitors = monitors;
                return Ok(());
            }
        }
        let Some(route) = &mut self.route else {
            let (cursor, mask) = self.x.pointer()?;
            if let Some(delta) = self.edge.sample(&self.monitors, cursor) {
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
            if matches!(
                input,
                Input::Key {
                    key: PhysicalKey {
                        page: 7,
                        usage: 0x29
                    },
                    down: true
                }
            ) && [0xe0, 0xe2]
                .into_iter()
                .all(|usage| route.held.keys.contains(&PhysicalKey { page: 7, usage }))
            {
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

pub(crate) struct LinuxInput(Arc<Mutex<Seat>>);

impl LinuxInput {
    pub(crate) fn start(queue: Arc<CaptureQueue>) -> io::Result<Self> {
        let mut x = X11::open()?;
        let monitors = x.monitors()?;
        let seat = Arc::new(Mutex::new(Seat {
            x,
            monitors,
            enabled: false,
            route: None,
            edge: EdgeTracker::default(),
            checked: Instant::now(),
        }));
        let weak = Arc::downgrade(&seat);
        thread::Builder::new()
            .name("miocube-x11-input".into())
            .spawn(move || {
                while let Some(shared) = weak.upgrade() {
                    let enabled = {
                        let mut seat = shared.lock().unwrap_or_else(|e| e.into_inner());
                        if seat.sample(&queue).is_err() {
                            seat.release(Some(End::Disconnected));
                        }
                        seat.enabled
                    };
                    drop(shared);
                    thread::sleep(Duration::from_millis(if enabled { 5 } else { 100 }));
                }
            })?;
        Ok(Self(seat))
    }

    fn seat(&self) -> MutexGuard<'_, Seat> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Drop for LinuxInput {
    fn drop(&mut self) {
        self.capture(false);
    }
}

impl DesktopHost for LinuxInput {
    fn interactive(&self) -> bool {
        self.seat().x.pointer().is_ok()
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
        if !enabled {
            seat.release(Some(End::Disabled));
        }
    }

    fn route(&self, generation: u64, stop: FocusStop, dragging: bool) -> bool {
        let mut seat = self.seat();
        if dragging || !seat.enabled || seat.route.is_some() || stop.is_cancelled() {
            return false;
        }
        let Ok((at, mask)) = seat.x.pointer() else {
            return false;
        };
        let Some(m) = seat.monitors.iter().find(|m| m.contains(at)) else {
            return false;
        };
        let center = Point::new((m.left + m.right) / 2, (m.top + m.bottom) / 2);
        if mask & 0x1f00 != 0 || seat.x.grab(center).is_err() {
            return false;
        }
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
        if !seat.enabled || seat.route.is_some() || stop.is_cancelled() {
            return false;
        }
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

    fn release(&self, event: Input) {
        let mut seat = self.seat();
        if seat.route.as_ref().is_some_and(|r| r.center.is_none()) {
            let _ = seat.x.inject(event);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn only_a_fresh_outward_approach_leaves_the_desktop() {
        let monitors = [Rect::new(0, 0, 100, 100), Rect::new(100, 0, 200, 100)];
        let mut edge = EdgeTracker::default();
        for x in [98, 99, 100, 198] {
            assert_eq!(edge.sample(&monitors, Point::new(x, 50)), None);
        }
        assert_eq!(
            edge.sample(&monitors, Point::new(199, 50)),
            Some(Point::new(1, 0))
        );
        assert_eq!(edge.sample(&monitors, Point::new(199, 50)), None);
        assert_eq!(edge.sample(&monitors, Point::new(198, 50)), None);
    }

    #[test]
    fn revoke_only_lifts_outstanding_presses_once() {
        let mut held = HeldInput::default();
        for (kind, code) in [(2, 38), (2, 37), (3, 38), (4, 1)] {
            record(&mut held, discrete(kind, code).unwrap());
        }
        assert_eq!(
            releases(&mut held).collect::<Vec<_>>(),
            [discrete(5, 1).unwrap(), discrete(3, 37).unwrap()]
        );
        assert_eq!(releases(&mut held).count(), 0);
    }

    #[test]
    fn portal_inventory_never_grants_control() {
        assert!(unavailable(SessionKind::Headless, false, false).is_some());
        assert!(unavailable(SessionKind::Wayland, true, true).is_some());
        assert!(unavailable(SessionKind::Wayland, false, true).is_some());
    }
}

//! Capture belongs to the installed interactive host. The Win32 callbacks only
//! update routing and enqueue events. The node owns authorization and the wire.
use std::{
    cell::OnceCell,
    collections::BTreeSet,
    io,
    mem::{size_of, zeroed},
    panic::{AssertUnwindSafe, catch_unwind},
    ptr::{null, null_mut},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::sync_channel,
    },
    thread::{self, JoinHandle},
};

use windows_sys::Win32::{
    Foundation::{HANDLE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::{EnumDisplayMonitors, HDC, HMONITOR},
    System::{
        LibraryLoader::GetModuleHandleW,
        Power::{
            HPOWERNOTIFY, RegisterSuspendResumeNotification, UnregisterSuspendResumeNotification,
        },
        RemoteDesktop::{
            NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification,
            WTSUnRegisterSessionNotification,
        },
        StationsAndDesktops::{
            CloseDesktop, DESKTOP_READOBJECTS, GetProcessWindowStation, GetThreadDesktop,
            GetUserObjectInformationW, OpenInputDesktop, UOI_FLAGS, UOI_NAME, USEROBJECTFLAGS,
        },
        Threading::{
            GetCurrentProcessId, GetCurrentThread, GetCurrentThreadId, SetThreadPriority,
            THREAD_PRIORITY_HIGHEST,
        },
    },
    UI::{
        HiDpi::{
            DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            SetThreadDpiAwarenessContext,
        },
        Input::{
            GetRawInputData,
            KeyboardAndMouse::{
                GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
                KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_ABSOLUTE,
                MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
                MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
                MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
                MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, SendInput,
                VK_LBUTTON, VK_MBUTTON, VK_PAUSE, VK_RBUTTON, VK_XBUTTON1, VK_XBUTTON2,
            },
            MOUSE_MOVE_ABSOLUTE, MOUSE_VIRTUAL_DESKTOP, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER,
            RID_INPUT, RIDEV_INPUTSINK, RIDEV_REMOVE, RIM_TYPEMOUSE, RegisterRawInputDevices,
        },
        WindowsAndMessaging::{
            CallNextHookEx, CreateWindowExW, DEVICE_NOTIFY_WINDOW_HANDLE, DefWindowProcW,
            DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, GetSystemMetrics,
            HC_ACTION, HHOOK, KBDLLHOOKSTRUCT, KillTimer, LLKHF_EXTENDED, MSG, MSLLHOOKSTRUCT,
            PBT_APMRESUMEAUTOMATIC, PBT_APMSUSPEND, PostMessageW, PostThreadMessageW,
            RegisterClassW, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN,
            SetTimer, SetWindowsHookExW, UnhookWindowsHookEx, UnregisterClassW, WH_KEYBOARD_LL,
            WH_MOUSE_LL, WM_APP, WM_DEVICECHANGE, WM_DISPLAYCHANGE, WM_INPUT, WM_KEYDOWN, WM_KEYUP,
            WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL,
            WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_POWERBROADCAST, WM_QUIT, WM_RBUTTONDOWN, WM_RBUTTONUP,
            WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER, WM_WTSSESSION_CHANGE, WM_XBUTTONDOWN,
            WM_XBUTTONUP, WNDCLASSW, WSF_VISIBLE, WTS_CONSOLE_CONNECT, WTS_CONSOLE_DISCONNECT,
            WTS_REMOTE_CONNECT, WTS_REMOTE_DISCONNECT, WTS_SESSION_LOCK, WTS_SESSION_LOGOFF,
            WTS_SESSION_UNLOCK, XBUTTON1,
        },
    },
};

use crate::{
    desktop_input::{Button, DesktopInputEndReason as End, Input, PhysicalKey, Point, Rect},
    native_desktop_input::{
        Capture, CaptureQueue, DesktopHost, DropCallbacks, FocusStop, HeldInput, IncomingDrag,
        PendingReleaseQueue, PrepareDrop,
    },
    native_file_transfer::DragSelection,
};

thread_local! {
    static CALLBACK: OnceCell<Arc<HookState>> = const { OnceCell::new() };
}

struct HookState {
    events: Arc<CaptureQueue>,
    router: Mutex<Router>,
    monitors: Mutex<Arc<[Rect]>>,
    alive: AtomicBool,
    marker: usize,
    pending_release: Mutex<PendingReleaseQueue>,
    edge: Mutex<Option<(Point, Point)>>,
    message_window: std::sync::atomic::AtomicIsize,
}

#[derive(Default)]
struct Router {
    enabled: bool,
    last_local_pointer: Option<Point>,
    last_absolute: Option<(usize, bool, Point)>,
    route: Option<Route>,
    receiving: Option<Route>,
    drag_routed: bool,
    remote_holds: BTreeSet<Press>,
    local_holds: BTreeSet<Press>,
}

impl Router {
    fn active(&self) -> Option<&Route> {
        self.route
            .as_ref()
            .filter(|route| !route.cancel.is_cancelled())
    }

    fn stop_incoming(&self, reason: End) {
        if let Some(route) = &self.receiving {
            route.cancel.end(reason);
        }
    }
}

struct Route {
    generation: u64,
    cancel: FocusStop,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Press {
    Key(PhysicalKey),
    Button(Button),
}

pub(crate) struct WindowsInput {
    hook: Arc<HookState>,
    thread_id: u32,
    window: usize,
    thread: Option<JoinHandle<()>>,
}

impl WindowsInput {
    pub(crate) fn start(events: Arc<CaptureQueue>) -> io::Result<Self> {
        let hook = Arc::new(HookState {
            events,
            router: Mutex::new(Router::default()),
            monitors: Mutex::new(monitor_rects()?.into()),
            alive: AtomicBool::new(false),
            marker: 0x4d69_6f43 ^ unsafe { GetCurrentProcessId() } as usize,
            pending_release: Mutex::new(PendingReleaseQueue::default()),
            edge: Default::default(),
            message_window: Default::default(),
        });
        let (ready, started) = sync_channel(1);
        let state = hook.clone();
        let thread = thread::Builder::new()
            .name("miocube-desktop-input".into())
            .spawn(move || {
                let result = HookRegistration::start(state.clone());
                let registration = match result {
                    Ok(registration) => registration,
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        return;
                    }
                };
                state
                    .message_window
                    .store(registration.window as isize, Ordering::Release);
                state.alive.store(true, Ordering::Release);
                if ready
                    .send(Ok((
                        unsafe { GetCurrentThreadId() },
                        registration.window as usize,
                    )))
                    .is_ok()
                {
                    let mut message = MSG::default();
                    while unsafe { GetMessageW(&mut message, null_mut(), 0, 0) } > 0 {
                        unsafe {
                            DispatchMessageW(&message);
                        }
                    }
                }
                state.alive.store(false, Ordering::Release);
                let mut router = state.router.lock().unwrap_or_else(|e| e.into_inner());
                router.stop_incoming(End::Closed);
                if let Some(route) = router.route.take() {
                    route.cancel.end(End::Closed);
                }
                drop(router);
                drop(registration);
                if interactive() {
                    let mut pending = state
                        .pending_release
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    pending.flush_in_order(|event| inject_event(state.marker, event));
                }
            })?;
        match started.recv() {
            Ok(Ok((thread_id, window))) => Ok(Self {
                hook,
                thread_id,
                window,
                thread: Some(thread),
            }),
            error => {
                let _ = thread.join();
                Err(match error {
                    Ok(Err(error)) => error,
                    _ => io::Error::other("desktop input thread stopped during setup"),
                })
            }
        }
    }
}

impl DesktopHost for WindowsInput {
    fn prepare_drop(
        &self,
        selection: DragSelection,
        focus: tokio_util::sync::CancellationToken,
        callbacks: DropCallbacks,
    ) -> PrepareDrop {
        Box::pin(async move {
            let incoming = crate::windows_file_drag::Incoming::prepare(
                selection,
                focus,
                callbacks,
                std::time::Duration::from_secs(2),
            )
            .await?;
            Ok(Box::new(incoming) as Box<dyn IncomingDrag>)
        })
    }

    fn interactive(&self) -> bool {
        self.hook.alive.load(Ordering::Acquire) && interactive()
    }

    fn monitors(&self) -> io::Result<Vec<Rect>> {
        monitor_rects()
    }

    fn monitor_snapshot(&self) -> Arc<[Rect]> {
        self.hook
            .monitors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn cursor(&self) -> io::Result<Point> {
        let _dpi = PhysicalPixels::enter()?;
        cursor()
    }

    fn capture(&self, enabled: bool) {
        self.hook
            .router
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .enabled = enabled;
        if !enabled {
            self.hook.clear_drag_edge();
        }
    }

    fn arm_drag_edge(&self, cursor: Point, delta: Point) {
        let mut point = self.hook.edge.lock().unwrap_or_else(|e| e.into_inner());
        if point.as_ref().is_some_and(|(at, _)| *at == cursor) {
            return;
        }
        *point = Some((cursor, delta));
        unsafe {
            PostMessageW(self.window as HWND, WM_DRAG_EDGE, 0, 0);
        }
    }

    fn route(&self, generation: u64, cancel: FocusStop, dragging: bool) -> bool {
        if !self
            .hook
            .pending_release
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
            || (!dragging && mouse_buttons_down())
        {
            return false;
        }
        let mut router = self.hook.router.lock().unwrap_or_else(|e| e.into_inner());
        let held = if dragging {
            router.local_holds.len() == 1
                && router.local_holds.contains(&Press::Button(Button::Left))
                && unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON)) < 0 }
        } else {
            router.local_holds.is_empty()
        };
        if !router.enabled || !held || !router.remote_holds.is_empty() {
            return false;
        }
        router.drag_routed = dragging;
        router.route = Some(Route { generation, cancel });
        true
    }

    fn held_input(&self) -> (std::time::Instant, HeldInput) {
        let router = self.hook.router.lock().unwrap_or_else(|e| e.into_inner());
        let mut held = HeldInput {
            dragging: router.drag_routed,
            ..HeldInput::default()
        };
        for press in &router.remote_holds {
            match press {
                Press::Key(key) => {
                    held.keys.insert(*key);
                }
                Press::Button(button) => {
                    held.buttons.insert(*button);
                }
            }
        }
        (std::time::Instant::now(), held)
    }

    fn receive_route(&self, generation: u64, cancel: FocusStop) -> bool {
        if !self
            .hook
            .pending_release
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
        {
            return false;
        }
        let mut router = self.hook.router.lock().unwrap_or_else(|e| e.into_inner());
        if !router.enabled || !router.local_holds.is_empty() || !router.remote_holds.is_empty() {
            return false;
        }
        router.receiving = Some(Route { generation, cancel });
        true
    }

    fn resume_local(&self, generation: u64) {
        let mut router = self.hook.router.lock().unwrap_or_else(|e| e.into_inner());
        if router
            .route
            .as_ref()
            .is_some_and(|route| route.generation == generation)
        {
            router.route = None;
            self.hook.clear_drag_edge();
        }
        if router
            .receiving
            .as_ref()
            .is_some_and(|route| route.generation == generation)
        {
            router.receiving = None;
        }
    }

    fn place(&self, point: Point) -> io::Result<()> {
        if !self.interactive() {
            return Err(io::Error::other("input desktop is unavailable"));
        }
        let bounds = Rect::bounds(&self.monitor_snapshot())
            .ok_or_else(|| io::Error::other("no desktop monitor"))?;
        inject_desktop_point(self.hook.marker, point, bounds)
    }

    fn inject(&self, event: Input) -> io::Result<()> {
        if !self.interactive() {
            return Err(io::Error::other("input desktop is unavailable"));
        }
        // SendInput cannot identify UIPI failures. For relative moves let the
        // receive lease judge progress from the cursor, even if insertion failed.
        let result = inject_event(self.hook.marker, event);
        if matches!(event, Input::Motion(_)) {
            Ok(())
        } else {
            result
        }
    }

    fn release(&self, event: Input) {
        let queued = {
            let mut pending = self
                .hook
                .pending_release
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            pending.release_or_queue(event, |input| self.inject(input))
        };
        if queued {
            unsafe {
                PostMessageW(self.window as HWND, WM_RETRY_RELEASE, 0, 0);
            }
        }
    }
}

pub(crate) fn inject_desktop_point(marker: usize, point: Point, bounds: Rect) -> io::Result<()> {
    let scale = |value: i32, start: i32, end: i32| {
        let distance = i64::from(value.clamp(start, end - 1) - start);
        ((distance * 65_536 + 32_768) / i64::from(end - start)) as i32
    };
    send_mouse(
        marker,
        MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK | MOUSEEVENTF_MOVE,
        0,
        scale(point.x, bounds.left, bounds.right),
        scale(point.y, bounds.top, bounds.bottom),
    )
}

pub(crate) fn inject_event(marker: usize, event: Input) -> io::Result<()> {
    match event {
        Input::Key { key, down } => send_key(marker, key, down),
        Input::Button { button, down } => {
            let (press, release, data) = match button {
                Button::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
                Button::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
                Button::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, 0),
                Button::Back => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 1),
                Button::Forward => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 2),
            };
            send_mouse(marker, if down { press } else { release }, data, 0, 0)
        }
        Input::Wheel { horizontal, delta } => {
            let flags = if horizontal {
                MOUSEEVENTF_HWHEEL
            } else {
                MOUSEEVENTF_WHEEL
            };
            send_mouse(marker, flags, i32::from(delta) as u32, 0, 0)
        }
        Input::Motion(delta) => send_mouse(marker, MOUSEEVENTF_MOVE, 0, delta.x, delta.y),
    }
}

impl Drop for WindowsInput {
    fn drop(&mut self) {
        unsafe {
            PostThreadMessageW(self.thread_id, WM_QUIT, 0, 0);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct HookRegistration {
    mouse: HHOOK,
    keyboard: HHOOK,
    window: HWND,
    power: HPOWERNOTIFY,
    session_notifications: bool,
    class: Vec<u16>,
    _dpi: PhysicalPixels,
}

impl HookRegistration {
    fn start(state: Arc<HookState>) -> io::Result<Self> {
        // Keep low-level hooks responsive when other threads saturate the CPU.
        // Scheduling policy may disallow the change; the hooks still work.
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
        }
        CALLBACK.with(|slot| slot.set(state).ok());
        let mut hooks = Self {
            mouse: null_mut(),
            keyboard: null_mut(),
            window: null_mut(),
            power: 0,
            session_notifications: false,
            class: "MioCubeDesktopInput".encode_utf16().chain([0]).collect(),
            _dpi: PhysicalPixels::enter()?,
        };
        if !interactive() {
            return Err(io::Error::other(
                "the Windows console desktop is not active",
            ));
        }
        let instance = unsafe { GetModuleHandleW(null()) };
        let class = WNDCLASSW {
            lpfnWndProc: Some(raw_window),
            hInstance: instance,
            lpszClassName: hooks.class.as_ptr(),
            ..WNDCLASSW::default()
        };
        if unsafe { RegisterClassW(&class) } == 0 {
            return Err(io::Error::last_os_error());
        }
        hooks.window = unsafe {
            CreateWindowExW(
                0,
                hooks.class.as_ptr(),
                null(),
                0,
                0,
                0,
                0,
                0,
                null_mut(),
                null_mut(),
                instance,
                null(),
            )
        };
        if hooks.window.is_null() {
            return Err(io::Error::last_os_error());
        }
        checked(
            unsafe { WTSRegisterSessionNotification(hooks.window, NOTIFY_FOR_THIS_SESSION) } != 0,
        )?;
        hooks.session_notifications = true;
        hooks.power =
            unsafe { RegisterSuspendResumeNotification(hooks.window, DEVICE_NOTIFY_WINDOW_HANDLE) };
        checked(hooks.power != 0)?;
        raw_mouse(hooks.window, RIDEV_INPUTSINK)?;
        hooks.keyboard =
            unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), instance, 0) };
        if hooks.keyboard.is_null() {
            return Err(io::Error::last_os_error());
        }
        hooks.mouse = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), instance, 0) };
        if hooks.mouse.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(hooks)
    }
}

impl Drop for HookRegistration {
    fn drop(&mut self) {
        crate::windows_file_drag::close_edge();
        if !self.keyboard.is_null() {
            unsafe {
                UnhookWindowsHookEx(self.keyboard);
            }
        }
        if !self.mouse.is_null() {
            unsafe {
                UnhookWindowsHookEx(self.mouse);
            }
        }
        if !self.window.is_null() {
            let _ = raw_mouse(null_mut(), RIDEV_REMOVE);
            unsafe {
                if self.power != 0 {
                    UnregisterSuspendResumeNotification(self.power);
                }
                if self.session_notifications {
                    WTSUnRegisterSessionNotification(self.window);
                }
                DestroyWindow(self.window);
            }
        }
        unsafe {
            UnregisterClassW(self.class.as_ptr(), GetModuleHandleW(null()));
        }
    }
}

fn raw_mouse(window: HWND, flags: u32) -> io::Result<()> {
    let device = RAWINPUTDEVICE {
        usUsagePage: 1,
        usUsage: 2,
        dwFlags: flags,
        hwndTarget: window,
    };
    checked(unsafe { RegisterRawInputDevices(&device, 1, size_of::<RAWINPUTDEVICE>() as u32) } != 0)
}

fn keyboard_input(state: &HookState, event: &KBDLLHOOKSTRUCT, message: u32) -> bool {
    if event.dwExtraInfo == state.marker {
        return false;
    }
    let down = match message {
        WM_KEYDOWN | WM_SYSKEYDOWN => true,
        WM_KEYUP | WM_SYSKEYUP => false,
        _ => return false,
    };
    let scan = if event.vkCode == u32::from(VK_PAUSE) {
        PAUSE
    } else {
        event.scanCode as u16
            | if event.flags & LLKHF_EXTENDED != 0 {
                EXTENDED
            } else {
                0
            }
    };
    let Some(key) = physical_key(scan) else {
        let router = state.router.lock().unwrap_or_else(|e| e.into_inner());
        router.stop_incoming(End::LocalInput);
        return router.active().is_some();
    };
    state.press(Press::Key(key), down, Input::Key { key, down })
}

fn mouse_input(state: &HookState, event: &MSLLHOOKSTRUCT, message: u32) -> bool {
    if event.dwExtraInfo == state.marker {
        return false;
    }
    let data = (event.mouseData >> 16) as u16;
    let button = match message {
        WM_LBUTTONDOWN | WM_LBUTTONUP => Button::Left,
        WM_RBUTTONDOWN | WM_RBUTTONUP => Button::Right,
        WM_MBUTTONDOWN | WM_MBUTTONUP => Button::Middle,
        WM_XBUTTONDOWN | WM_XBUTTONUP => {
            if data == XBUTTON1 {
                Button::Back
            } else {
                Button::Forward
            }
        }
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            return state.forward(Input::Wheel {
                horizontal: message == WM_MOUSEHWHEEL,
                delta: data as i16,
            });
        }
        WM_MOUSEMOVE => {
            let mut router = state.router.lock().unwrap_or_else(|e| e.into_inner());
            router.stop_incoming(End::LocalInput);
            if router.active().is_some() {
                return true;
            }
            let cursor = Point::new(event.pt.x, event.pt.y);
            let left_held = router.local_holds.len() == 1
                && router.local_holds.contains(&Press::Button(Button::Left));
            if let Some(previous) = router.last_local_pointer.replace(cursor)
                && router.enabled
                && (router.local_holds.is_empty() || left_held)
                && router.remote_holds.is_empty()
                && previous != cursor
            {
                // The OS pointer can reach the seam via relative or absolute
                // input. Only a later OLE DragEnter identifies a held file.
                let _ = state.events.push(Capture::Motion {
                    cursor,
                    delta: cursor.relative_to(previous),
                    left_held,
                });
            }
            return false;
        }
        _ => return false,
    };
    let down = matches!(
        message,
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
    );
    state.press(Press::Button(button), down, Input::Button { button, down })
}

impl HookState {
    fn send(&self, route: &Route, input: Input) -> bool {
        if self.events.push(Capture::Event {
            generation: route.generation,
            captured_at: std::time::Instant::now(),
            input,
        }) {
            return true;
        }
        route.cancel.end(End::InputQueueFull);
        false
    }

    fn forward(&self, input: Input) -> bool {
        let router = self.router.lock().unwrap_or_else(|e| e.into_inner());
        router.stop_incoming(End::LocalInput);
        if let Some(route) = router.active() {
            self.send(route, input);
            return true;
        }
        false
    }

    fn clear_drag_edge(&self) {
        if self
            .edge
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .is_some()
        {
            unsafe {
                PostMessageW(
                    self.message_window.load(Ordering::Acquire) as HWND,
                    WM_DRAG_EDGE,
                    0,
                    0,
                );
            }
        }
    }

    fn press(&self, press: Press, down: bool, input: Input) -> bool {
        let mut router = self.router.lock().unwrap_or_else(|e| e.into_inner());
        router.stop_incoming(End::LocalInput);
        let key = |usage| Press::Key(PhysicalKey { page: 7, usage });
        if down
            && press == key(0x29)
            && (router.drag_routed
                || (router.remote_holds.contains(&key(0xe0))
                    && router.remote_holds.contains(&key(0xe2))))
            && let Some(route) = router.active()
        {
            route.cancel.end(End::Escape);
            router.remote_holds.insert(press);
            return true;
        }
        if press == Press::Button(Button::Left) && !down {
            self.clear_drag_edge();
            if router.drag_routed {
                router.drag_routed = false;
                router.local_holds.remove(&press);
                if let Some(route) = router.active() {
                    self.send(route, input);
                }
                // The local Explorer drag also needs its real button-up.
                return false;
            }
        }
        if let Some(route) = router.active() {
            // Admission failure may end the route, but this press already
            // belonged to it. Its down and up both stay out of the local app.
            self.send(route, input);
            if down {
                router.remote_holds.insert(press);
            } else {
                router.remote_holds.remove(&press);
            }
            return true;
        }
        if router.remote_holds.contains(&press) {
            if !down {
                router.remote_holds.remove(&press);
            }
            return true;
        }
        if down {
            router.local_holds.insert(press);
        } else {
            router.local_holds.remove(&press);
        }
        false
    }

    fn motion(&self, delta: Point) {
        if delta == Point::default() {
            return;
        }
        let router = self.router.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(route) = router.active() {
            self.send(route, Input::Motion(delta));
        } else if router.enabled
            && (router.local_holds.is_empty()
                || (router.local_holds.len() == 1
                    && router.local_holds.contains(&Press::Button(Button::Left))))
            && router.remote_holds.is_empty()
            && let Ok(cursor) = cursor()
        {
            let _ = self.events.push(Capture::Motion {
                cursor,
                delta,
                left_held: !router.local_holds.is_empty(),
            });
        }
    }
}

fn refresh_displays(state: &HookState) {
    let Ok(monitors) = monitor_rects() else {
        return;
    };
    let mut snapshot = state.monitors.lock().unwrap_or_else(|e| e.into_inner());
    if snapshot.as_ref() == monitors {
        return;
    }
    *snapshot = monitors.into();
    drop(snapshot);
    let mut router = state.router.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(route) = router.route.take() {
        route.cancel.end(End::DisplayChanged);
    }
    router.stop_incoming(End::DisplayChanged);
    router.last_local_pointer = None;
    router.last_absolute = None;
    state.clear_drag_edge();
}

fn catch_callback<T>(callback: impl FnOnce() -> T) -> Option<T> {
    match catch_unwind(AssertUnwindSafe(callback)) {
        Ok(value) => Some(value),
        Err(payload) => {
            // The panic hook already recorded it. A custom panic payload's
            // destructor could itself panic, so don't run it on the FFI stack.
            std::mem::forget(payload);
            None
        }
    }
}

unsafe extern "system" fn keyboard_hook(code: i32, message: WPARAM, data: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32
        && catch_callback(|| {
            CALLBACK.with(|slot| {
                slot.get().is_some_and(|state| {
                    keyboard_input(
                        state,
                        unsafe { &*(data as *const KBDLLHOOKSTRUCT) },
                        message as u32,
                    )
                })
            })
        }) == Some(true)
    {
        return 1;
    }
    unsafe { CallNextHookEx(null_mut(), code, message, data) }
}

unsafe extern "system" fn mouse_hook(code: i32, message: WPARAM, data: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32
        && catch_callback(|| {
            CALLBACK.with(|slot| {
                slot.get().is_some_and(|state| {
                    mouse_input(
                        state,
                        unsafe { &*(data as *const MSLLHOOKSTRUCT) },
                        message as u32,
                    )
                })
            })
        }) == Some(true)
    {
        return 1;
    }
    unsafe { CallNextHookEx(null_mut(), code, message, data) }
}

const WM_DRAG_EDGE: u32 = WM_APP + 2;
const WM_RETRY_RELEASE: u32 = WM_APP + 1;
const RELEASE_TIMER: usize = 1;

unsafe extern "system" fn raw_window(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    catch_callback(|| raw_window_message(window, message, wparam, lparam))
        .flatten()
        .unwrap_or_else(|| unsafe { DefWindowProcW(window, message, wparam, lparam) })
}

fn raw_window_message(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> Option<LRESULT> {
    if message == WM_DISPLAYCHANGE
        || message == WM_DEVICECHANGE
        || (message == WM_POWERBROADCAST && wparam as u32 == PBT_APMRESUMEAUTOMATIC)
        || (message == WM_WTSSESSION_CHANGE
            && matches!(
                wparam as u32,
                WTS_CONSOLE_CONNECT | WTS_REMOTE_CONNECT | WTS_SESSION_UNLOCK
            ))
    {
        CALLBACK.with(|slot| {
            if let Some(state) = slot.get() {
                refresh_displays(state);
            }
        });
    }
    if (message == WM_POWERBROADCAST && wparam as u32 == PBT_APMSUSPEND)
        || (message == WM_WTSSESSION_CHANGE
            && matches!(
                wparam as u32,
                WTS_CONSOLE_DISCONNECT
                    | WTS_REMOTE_DISCONNECT
                    | WTS_SESSION_LOCK
                    | WTS_SESSION_LOGOFF
            ))
    {
        CALLBACK.with(|slot| {
            if let Some(state) = slot.get() {
                let mut router = state.router.lock().unwrap_or_else(|e| e.into_inner());
                let reason = if message == WM_POWERBROADCAST {
                    End::Suspended
                } else {
                    End::SessionLocked
                };
                if let Some(route) = router.route.take() {
                    route.cancel.end(reason);
                }
                router.stop_incoming(reason);
                // Key-up may be delivered to the lock desktop. Start the next
                // local gesture with the state of the newly active desktop.
                router.local_holds.clear();
                router.remote_holds.clear();
                router.drag_routed = false;
                router.last_local_pointer = None;
                router.last_absolute = None;
                state.clear_drag_edge();
            }
        });
        return Some(1);
    }
    if message == WM_DRAG_EDGE {
        CALLBACK.with(|slot| {
            if let Some(state) = slot.get() {
                let edge = *state.edge.lock().unwrap_or_else(|e| e.into_inner());
                crate::windows_file_drag::update_edge(edge, state.events.clone());
            }
        });
        return Some(0);
    }
    if message == WM_INPUT {
        let mut raw = RAWINPUT::default();
        let mut size = size_of::<RAWINPUT>() as u32;
        let read = unsafe {
            GetRawInputData(
                lparam as _,
                RID_INPUT,
                (&mut raw as *mut RAWINPUT).cast(),
                &mut size,
                size_of::<RAWINPUTHEADER>() as u32,
            )
        };
        if read != u32::MAX && raw.header.dwType == RIM_TYPEMOUSE {
            let mouse = unsafe { raw.data.mouse };
            CALLBACK.with(|slot| {
                if let Some(state) = slot.get()
                    && mouse.ulExtraInformation != state.marker as u32
                {
                    // Precision touchpads and software input can have a null
                    // device handle. Filter our own injection by its marker.
                    let position = Point::new(mouse.lLastX, mouse.lLastY);
                    let delta = if mouse.usFlags & MOUSE_MOVE_ABSOLUTE == 0 {
                        position
                    } else {
                        let virtual_desktop = mouse.usFlags & MOUSE_VIRTUAL_DESKTOP != 0;
                        let (width, height) = if virtual_desktop {
                            (SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN)
                        } else {
                            (SM_CXSCREEN, SM_CYSCREEN)
                        };
                        let pixel = |value: i32, metric| {
                            let extent = unsafe { GetSystemMetrics(metric) }.saturating_sub(1);
                            (i64::from(value) * i64::from(extent) / 65535)
                                .clamp(i64::from(i32::MIN), i64::from(i32::MAX))
                                as i32
                        };
                        let at = Point::new(pixel(position.x, width), pixel(position.y, height));
                        let device = raw.header.hDevice as usize;
                        state
                            .router
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .last_absolute
                            .replace((device, virtual_desktop, at))
                            .filter(|(prior, screen, _)| {
                                *prior == device && *screen == virtual_desktop
                            })
                            .map_or(Point::default(), |(_, _, previous)| {
                                at.relative_to(previous)
                            })
                    };
                    state.motion(delta);
                }
            });
        }
    }
    if message == WM_RETRY_RELEASE {
        unsafe {
            SetTimer(window, RELEASE_TIMER, 100, None);
        }
    } else if message == WM_TIMER && wparam == RELEASE_TIMER {
        CALLBACK.with(|slot| {
            if let Some(state) = slot.get()
                && interactive()
            {
                let pending = match state.pending_release.try_lock() {
                    Ok(guard) => Some(guard),
                    Err(std::sync::TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
                    Err(std::sync::TryLockError::WouldBlock) => None,
                };
                if let Some(mut pending) = pending
                    && pending.flush_in_order(|event| inject_event(state.marker, event))
                {
                    unsafe {
                        KillTimer(window, RELEASE_TIMER);
                    }
                }
            }
        });
    }
    // WM_INPUT in particular still needs default processing for OS cleanup.
    None
}

fn send_mouse(marker: usize, flags: u32, data: u32, dx: i32, dy: i32) -> io::Result<()> {
    send_input(INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: marker,
            },
        },
    })
}

fn send_key(marker: usize, key: PhysicalKey, down: bool) -> io::Result<()> {
    let scan = KEYS
        .iter()
        .find_map(|&(scan, page, usage)| (page == key.page && usage == key.usage).then_some(scan))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "unsupported physical key"))?;
    let release = if down { 0 } else { KEYEVENTF_KEYUP };
    let (vk, scan, flags) = if scan == PAUSE {
        (VK_PAUSE, 0, release)
    } else {
        let extended = if scan & EXTENDED != 0 {
            KEYEVENTF_EXTENDEDKEY
        } else {
            0
        };
        (0, scan & 0xff, KEYEVENTF_SCANCODE | extended | release)
    };
    send_input(INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: marker,
            },
        },
    })
}

fn send_input(input: INPUT) -> io::Result<()> {
    if unsafe { SendInput(1, &input, size_of::<INPUT>() as i32) } != 1 {
        return Err(io::Error::other("Windows did not insert the input event"));
    }
    Ok(())
}

fn cursor() -> io::Result<Point> {
    let mut point = POINT::default();
    checked(unsafe { GetCursorPos(&mut point) } != 0)?;
    Ok(Point::new(point.x, point.y))
}

fn mouse_buttons_down() -> bool {
    [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2]
        .iter()
        .any(|&key| unsafe { GetAsyncKeyState(i32::from(key)) } < 0)
}

pub(crate) fn monitor_rects() -> io::Result<Vec<Rect>> {
    let _dpi = PhysicalPixels::enter()?;
    let mut monitors = Vec::<Rect>::new();
    checked(
        unsafe {
            EnumDisplayMonitors(
                null_mut(),
                null(),
                Some(collect_monitor),
                (&mut monitors as *mut Vec<Rect>) as _,
            )
        } != 0,
    )?;
    monitors.sort_unstable_by_key(|r| (r.left, r.top, r.right, r.bottom));
    monitors.dedup();
    Ok(monitors)
}

unsafe extern "system" fn collect_monitor(
    _monitor: HMONITOR,
    _dc: HDC,
    rect: *mut RECT,
    data: LPARAM,
) -> i32 {
    catch_callback(|| {
        let target = unsafe { &mut *(data as *mut Vec<Rect>) };
        let rect = unsafe { &*rect };
        target.push(Rect::new(rect.left, rect.top, rect.right, rect.bottom));
        1
    })
    .unwrap_or(0)
}

pub(crate) fn interactive() -> bool {
    let mut needed = 0;
    let mut station: USEROBJECTFLAGS = unsafe { zeroed() };
    let visible = unsafe {
        GetUserObjectInformationW(
            GetProcessWindowStation(),
            UOI_FLAGS,
            (&mut station as *mut USEROBJECTFLAGS).cast(),
            size_of::<USEROBJECTFLAGS>() as u32,
            &mut needed,
        ) != 0
            && station.dwFlags & WSF_VISIBLE as u32 != 0
    };
    if !visible {
        return false;
    }
    let desktop = unsafe { OpenInputDesktop(0, 0, DESKTOP_READOBJECTS) };
    if desktop.is_null() {
        return false;
    }
    let current = unsafe { GetThreadDesktop(GetCurrentThreadId()) };
    let active = default_desktop(desktop) && default_desktop(current);
    unsafe {
        CloseDesktop(desktop);
    }
    active
}

fn default_desktop(handle: HANDLE) -> bool {
    let mut name = [0_u16; 64];
    let mut needed = 0;
    (unsafe {
        GetUserObjectInformationW(
            handle,
            UOI_NAME,
            name.as_mut_ptr().cast(),
            size_of::<[u16; 64]>() as u32,
            &mut needed,
        )
    } != 0)
        && name[..8] == [68, 101, 102, 97, 117, 108, 116, 0]
}

pub(crate) struct PhysicalPixels(DPI_AWARENESS_CONTEXT);

impl PhysicalPixels {
    pub(crate) fn enter() -> io::Result<Self> {
        let previous =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        checked(!previous.is_null())?;
        Ok(Self(previous))
    }
}

impl Drop for PhysicalPixels {
    fn drop(&mut self) {
        unsafe {
            SetThreadDpiAwarenessContext(self.0);
        }
    }
}

fn checked(success: bool) -> io::Result<()> {
    if success {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

const EXTENDED: u16 = 0x100;
const PAUSE: u16 = 0x200;

fn physical_key(scan: u16) -> Option<PhysicalKey> {
    KEYS.iter()
        .find_map(|&(mapped, page, usage)| (mapped == scan).then_some(PhysicalKey { page, usage }))
}

// PC Set 1 scan codes and the corresponding USB HID physical usages.
const KEYS: &[(u16, u16, u16)] = &[
    (0x01, 7, 0x29),
    (0x02, 7, 0x1e),
    (0x03, 7, 0x1f),
    (0x04, 7, 0x20),
    (0x05, 7, 0x21),
    (0x06, 7, 0x22),
    (0x07, 7, 0x23),
    (0x08, 7, 0x24),
    (0x09, 7, 0x25),
    (0x0a, 7, 0x26),
    (0x0b, 7, 0x27),
    (0x0c, 7, 0x2d),
    (0x0d, 7, 0x2e),
    (0x0e, 7, 0x2a),
    (0x0f, 7, 0x2b),
    (0x10, 7, 0x14),
    (0x11, 7, 0x1a),
    (0x12, 7, 0x08),
    (0x13, 7, 0x15),
    (0x14, 7, 0x17),
    (0x15, 7, 0x1c),
    (0x16, 7, 0x18),
    (0x17, 7, 0x0c),
    (0x18, 7, 0x12),
    (0x19, 7, 0x13),
    (0x1a, 7, 0x2f),
    (0x1b, 7, 0x30),
    (0x1c, 7, 0x28),
    (0x1d, 7, 0xe0),
    (0x1e, 7, 0x04),
    (0x1f, 7, 0x16),
    (0x20, 7, 0x07),
    (0x21, 7, 0x09),
    (0x22, 7, 0x0a),
    (0x23, 7, 0x0b),
    (0x24, 7, 0x0d),
    (0x25, 7, 0x0e),
    (0x26, 7, 0x0f),
    (0x27, 7, 0x33),
    (0x28, 7, 0x34),
    (0x29, 7, 0x35),
    (0x2a, 7, 0xe1),
    (0x2b, 7, 0x31),
    (0x2c, 7, 0x1d),
    (0x2d, 7, 0x1b),
    (0x2e, 7, 0x06),
    (0x2f, 7, 0x19),
    (0x30, 7, 0x05),
    (0x31, 7, 0x11),
    (0x32, 7, 0x10),
    (0x33, 7, 0x36),
    (0x34, 7, 0x37),
    (0x35, 7, 0x38),
    (0x36, 7, 0xe5),
    (0x37, 7, 0x55),
    (0x38, 7, 0xe2),
    (0x39, 7, 0x2c),
    (0x3a, 7, 0x39),
    (0x3b, 7, 0x3a),
    (0x3c, 7, 0x3b),
    (0x3d, 7, 0x3c),
    (0x3e, 7, 0x3d),
    (0x3f, 7, 0x3e),
    (0x40, 7, 0x3f),
    (0x41, 7, 0x40),
    (0x42, 7, 0x41),
    (0x43, 7, 0x42),
    (0x44, 7, 0x43),
    (0x45, 7, 0x53),
    (0x46, 7, 0x47),
    (0x47, 7, 0x5f),
    (0x48, 7, 0x60),
    (0x49, 7, 0x61),
    (0x4a, 7, 0x56),
    (0x4b, 7, 0x5c),
    (0x4c, 7, 0x5d),
    (0x4d, 7, 0x5e),
    (0x4e, 7, 0x57),
    (0x4f, 7, 0x59),
    (0x50, 7, 0x5a),
    (0x51, 7, 0x5b),
    (0x52, 7, 0x62),
    (0x53, 7, 0x63),
    (0x56, 7, 0x64),
    (0x57, 7, 0x44),
    (0x58, 7, 0x45),
    (0x64, 7, 0x68),
    (0x65, 7, 0x69),
    (0x66, 7, 0x6a),
    (0x67, 7, 0x6b),
    (0x68, 7, 0x6c),
    (0x69, 7, 0x6d),
    (0x6a, 7, 0x6e),
    (0x6b, 7, 0x6f),
    (0x6c, 7, 0x70),
    (0x6d, 7, 0x71),
    (0x6e, 7, 0x72),
    (0x76, 7, 0x73),
    (0x70, 7, 0x88),
    (0x73, 7, 0x87),
    (0x79, 7, 0x8a),
    (0x7b, 7, 0x8b),
    (0x7d, 7, 0x89),
    (0x7e, 7, 0x85),
    (0x11c, 7, 0x58),
    (0x11d, 7, 0xe4),
    (0x135, 7, 0x54),
    (0x137, 7, 0x46),
    (0x138, 7, 0xe6),
    (0x147, 7, 0x4a),
    (0x148, 7, 0x52),
    (0x149, 7, 0x4b),
    (0x14b, 7, 0x50),
    (0x14d, 7, 0x4f),
    (0x14f, 7, 0x4d),
    (0x150, 7, 0x51),
    (0x151, 7, 0x4e),
    (0x152, 7, 0x49),
    (0x153, 7, 0x4c),
    (0x15b, 7, 0xe3),
    (0x15c, 7, 0xe7),
    (0x15d, 7, 0x65),
    (PAUSE, 7, 0x48),
    (0x110, 0x0c, 0xb6),
    (0x119, 0x0c, 0xb5),
    (0x120, 0x0c, 0xe2),
    (0x122, 0x0c, 0xcd),
    (0x124, 0x0c, 0xb7),
    (0x12e, 0x0c, 0xea),
    (0x130, 0x0c, 0xe9),
];

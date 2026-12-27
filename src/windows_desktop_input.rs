//! Capture belongs to the installed interactive host. The Win32 callbacks only
//! update routing and enqueue events. The node owns authorization and the wire.
pub(crate) mod keymap;

use keymap::{ScanCode, key_send_encoding};
use std::{
    cell::OnceCell,
    collections::BTreeSet,
    io,
    mem::{size_of, zeroed},
    panic::{AssertUnwindSafe, catch_unwind},
    ptr::{null, null_mut},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering},
        mpsc::{self, SyncSender, sync_channel},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use miocube_windows_media::desktop_switch::{DesktopKind, DesktopSwitchPolicy, InputDesktopBinder};

use windows::Win32::UI::{
    Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
    WindowsAndMessaging::{EVENT_SYSTEM_DESKTOPSWITCH, WINEVENT_OUTOFCONTEXT},
};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, HANDLE, HWND, LPARAM, LRESULT, POINT, RECT, WAIT_FAILED, WAIT_OBJECT_0, WPARAM,
    },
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
            CreateEventW, GetCurrentProcessId, GetCurrentThread, GetCurrentThreadId, INFINITE,
            SetEvent, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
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
                MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
                MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
                MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
                MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, SendInput,
                VK_LBUTTON, VK_MBUTTON, VK_NUMLOCK, VK_PAUSE, VK_RBUTTON, VK_XBUTTON1, VK_XBUTTON2,
            },
            MOUSE_MOVE_ABSOLUTE, MOUSE_VIRTUAL_DESKTOP, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER,
            RID_INPUT, RIDEV_INPUTSINK, RIDEV_REMOVE, RIM_TYPEMOUSE, RegisterRawInputDevices,
        },
        WindowsAndMessaging::{
            CallNextHookEx, CreateWindowExW, DEVICE_NOTIFY_WINDOW_HANDLE, DefWindowProcW,
            DestroyWindow, DispatchMessageW, GetCursorPos, GetSystemMetrics, HC_ACTION, HHOOK,
            KBDLLHOOKSTRUCT, KillTimer, LLKHF_EXTENDED, MSG, MSLLHOOKSTRUCT, MWMO_INPUTAVAILABLE,
            MsgWaitForMultipleObjectsEx, PBT_APMRESUMEAUTOMATIC, PBT_APMSUSPEND, PM_REMOVE,
            PeekMessageW, PostMessageW, PostQuitMessage, QS_ALLINPUT, RegisterClassW, SM_CXSCREEN,
            SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN, SetTimer, SetWindowsHookExW,
            UnhookWindowsHookEx, UnregisterClassW, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_APP,
            WM_DEVICECHANGE, WM_DISPLAYCHANGE, WM_INPUT, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN,
            WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE,
            WM_MOUSEWHEEL, WM_POWERBROADCAST, WM_QUIT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSKEYDOWN,
            WM_SYSKEYUP, WM_TIMER, WM_WTSSESSION_CHANGE, WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSW,
            WSF_VISIBLE, WTS_CONSOLE_CONNECT, WTS_CONSOLE_DISCONNECT, WTS_REMOTE_CONNECT,
            WTS_REMOTE_DISCONNECT, WTS_SESSION_LOCK, WTS_SESSION_LOGOFF, WTS_SESSION_UNLOCK,
            XBUTTON1,
        },
    },
};

use crate::{
    desktop_input::{Button, DesktopInputEndReason as End, Input, PhysicalKey, Point, Rect},
    native_desktop_input::{
        Capture, CaptureQueue, DesktopDragHost, DesktopHost, DropCallbacks, FocusStop, HeldInput,
        IncomingDrag, LOCAL_DRAG_GESTURE, PendingReleaseQueue, PrepareDrop, can_route_presses,
        force_return,
    },
    native_file_transfer::DragSelection,
};

thread_local! {
    static CALLBACK: OnceCell<Arc<HookState>> = const { OnceCell::new() };
}

/// Manual-reset Win32 event shared between `WindowsInput::drop` and every hook
/// generation's `MsgWaitForMultipleObjectsEx` loop so shutdown can never miss a
/// wakeup during startup or hook-thread recycling.
struct ShutdownEvent(HANDLE);

unsafe impl Send for ShutdownEvent {}
unsafe impl Sync for ShutdownEvent {}

impl ShutdownEvent {
    fn new() -> io::Result<Self> {
        let handle = unsafe { CreateEventW(null(), 1, 0, null()) };
        if handle.is_null() {
            Err(io::Error::last_os_error())
        } else {
            Ok(Self(handle))
        }
    }

    fn signal(&self) {
        unsafe {
            let _ = SetEvent(self.0);
        }
    }

    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for ShutdownEvent {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct HookState {
    events: Arc<CaptureQueue>,
    router: Mutex<Router>,
    monitors: Mutex<Arc<[Rect]>>,
    alive: AtomicBool,
    marker: usize,
    pending_release: Arc<Mutex<PendingReleaseQueue>>,
    edge: Option<crate::windows_file_drag::EdgeTargetThread>,
    message_window: AtomicIsize,
    policy: DesktopSwitchPolicy,
    bound_desktop: Mutex<Option<DesktopKind>>,
    shutdown: AtomicBool,
    shutdown_event: ShutdownEvent,
}

#[derive(Default)]
struct Router {
    enabled: bool,
    last_local_pointer: Option<Point>,
    edge_candidate: bool,
    last_absolute: Option<(usize, bool, Point)>,
    route: Option<Route>,
    receiving: Option<Route>,
    drag_routed: bool,
    drag_escaped: bool,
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

    fn resume_local_generation(&mut self, generation: u64) -> bool {
        let mut cleared_outgoing = false;
        if self
            .route
            .as_ref()
            .is_some_and(|route| route.generation == generation)
        {
            self.route = None;
            self.drag_routed = false;
            cleared_outgoing = true;
        }
        if self
            .receiving
            .as_ref()
            .is_some_and(|route| route.generation == generation)
        {
            self.receiving = None;
        }
        cleared_outgoing
    }

    fn recycle_generation(&mut self) -> Option<Route> {
        let route = self.route.take();
        self.local_holds.clear();
        self.remote_holds.clear();
        self.drag_routed = false;
        self.drag_escaped = false;
        self.last_local_pointer = None;
        self.edge_candidate = false;
        self.last_absolute = None;
        route
    }

    /// Escape reaches Explorer and prevents a new arm until the held gesture ends.
    fn cancel_drag_on_escape(&mut self, press: Press, down: bool) -> Option<Option<Route>> {
        if !down
            || press
                != Press::Key(PhysicalKey {
                    page: 7,
                    usage: 0x29,
                })
        {
            return None;
        }
        let left_down = self.local_holds.contains(&Press::Button(Button::Left));
        if !self.drag_routed && (!left_down || self.active().is_some()) {
            return None;
        }
        self.drag_escaped = left_down;
        self.local_holds.insert(press);
        let route = self.drag_routed.then(|| self.route.take()).flatten();
        self.drag_routed = false;
        Some(route)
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

enum InjectOp {
    Place {
        desktop: String,
        point: Point,
        reply: SyncSender<io::Result<()>>,
    },
    Event {
        desktop: String,
        event: Input,
        reply: SyncSender<io::Result<()>>,
    },
    Cursor {
        desktop: String,
        reply: SyncSender<io::Result<Point>>,
    },
    Monitors {
        reply: SyncSender<io::Result<Vec<Rect>>>,
    },
    Release {
        event: Input,
    },
    FlushReleases {
        reply: SyncSender<bool>,
    },
    Stop,
}

/// Pure windowless, hookless OS thread dedicated to `SetThreadDesktop` + `SendInput`
/// / `GetCursorPos` / `EnumDisplayMonitors` + pending release retry scheduling in
/// `service_agent` mode so secure-desktop transitions never run `SetThreadDesktop`
/// on a hooked or UI thread and never strand queued key/button releases across
/// hook-thread recycling.
struct InjectWorker {
    tx: mpsc::Sender<InjectOp>,
    thread: Option<JoinHandle<()>>,
}

fn bind_for_input(binder: &mut InputDesktopBinder, expected: &str) -> io::Result<()> {
    let bound = binder.sync()?;
    if bound.desktop_name != expected {
        return Err(io::Error::other("input desktop changed before dispatch"));
    }
    Ok(())
}

impl InjectWorker {
    fn start(
        marker: usize,
        policy: DesktopSwitchPolicy,
        pending_release: Arc<Mutex<PendingReleaseQueue>>,
    ) -> io::Result<Self> {
        let (tx, rx) = mpsc::channel::<InjectOp>();
        let thread = thread::Builder::new()
            .name("miocube-desktop-inject".into())
            .spawn(move || {
                let mut binder = InputDesktopBinder::new(policy);
                let flush_pending = |binder: &mut InputDesktopBinder| -> bool {
                    let mut pending = pending_release.lock().unwrap_or_else(|e| e.into_inner());
                    if pending.is_empty() {
                        return true;
                    }
                    if binder.sync().is_ok() {
                        pending.flush_in_order(|event| inject_event(marker, event))
                    } else {
                        false
                    }
                };
                loop {
                    let has_pending = !pending_release
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .is_empty();
                    let next = if has_pending {
                        match rx.recv_timeout(Duration::from_millis(100)) {
                            Ok(op) => Some(op),
                            Err(mpsc::RecvTimeoutError::Timeout) => {
                                let _ = flush_pending(&mut binder);
                                continue;
                            }
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    } else {
                        rx.recv().ok()
                    };
                    let Some(op) = next else {
                        break;
                    };
                    match op {
                        InjectOp::Place {
                            desktop,
                            point,
                            reply,
                        } => {
                            let _ = flush_pending(&mut binder);
                            let result = bind_for_input(&mut binder, &desktop).and_then(|()| {
                                let bounds = Rect::bounds(&monitor_rects()?)
                                    .ok_or_else(|| io::Error::other("no desktop monitor"))?;
                                inject_desktop_point(marker, point, bounds)
                            });
                            let _ = reply.send(result);
                        }
                        InjectOp::Event {
                            desktop,
                            event,
                            reply,
                        } => {
                            let _ = flush_pending(&mut binder);
                            let result = bind_for_input(&mut binder, &desktop)
                                .and_then(|()| inject_event(marker, event));
                            let _ = reply.send(result);
                        }
                        InjectOp::Cursor { desktop, reply } => {
                            let result = bind_for_input(&mut binder, &desktop)
                                .and_then(|()| PhysicalPixels::enter())
                                .and_then(|_dpi| cursor());
                            let _ = reply.send(result);
                        }
                        InjectOp::Monitors { reply } => {
                            let result = match binder.sync() {
                                Ok(_) => monitor_rects(),
                                Err(err) => Err(err),
                            };
                            let _ = reply.send(result);
                        }
                        InjectOp::Release { event } => {
                            let mut pending =
                                pending_release.lock().unwrap_or_else(|e| e.into_inner());
                            let _ = pending.release_or_queue(event, |input| {
                                binder.sync()?;
                                inject_event(marker, input)
                            });
                        }
                        InjectOp::FlushReleases { reply } => {
                            let _ = reply.send(flush_pending(&mut binder));
                        }
                        InjectOp::Stop => break,
                    }
                }
            })?;
        Ok(Self {
            tx,
            thread: Some(thread),
        })
    }

    fn place(&self, point: Point) -> io::Result<()> {
        let (_, desktop) = InputDesktopBinder::query_active_desktop()?;
        let (reply, rx) = sync_channel(1);
        self.tx
            .send(InjectOp::Place {
                desktop,
                point,
                reply,
            })
            .map_err(|_| io::Error::other("desktop inject worker closed"))?;
        rx.recv()
            .map_err(|_| io::Error::other("desktop inject worker dropped reply"))?
    }

    fn inject(&self, event: Input) -> io::Result<()> {
        let (_, desktop) = InputDesktopBinder::query_active_desktop()?;
        let (reply, rx) = sync_channel(1);
        self.tx
            .send(InjectOp::Event {
                desktop,
                event,
                reply,
            })
            .map_err(|_| io::Error::other("desktop inject worker closed"))?;
        rx.recv()
            .map_err(|_| io::Error::other("desktop inject worker dropped reply"))?
    }

    fn cursor(&self) -> io::Result<Point> {
        let (_, desktop) = InputDesktopBinder::query_active_desktop()?;
        let (reply, rx) = sync_channel(1);
        self.tx
            .send(InjectOp::Cursor { desktop, reply })
            .map_err(|_| io::Error::other("desktop inject worker closed"))?;
        rx.recv()
            .map_err(|_| io::Error::other("desktop inject worker dropped reply"))?
    }

    fn monitors(&self) -> io::Result<Vec<Rect>> {
        let (reply, rx) = sync_channel(1);
        self.tx
            .send(InjectOp::Monitors { reply })
            .map_err(|_| io::Error::other("desktop inject worker closed"))?;
        rx.recv()
            .map_err(|_| io::Error::other("desktop inject worker dropped reply"))?
    }

    fn release_event(&self, event: Input) {
        let _ = self.tx.send(InjectOp::Release { event });
    }

    fn flush_releases(&self) {
        let (reply, rx) = sync_channel(1);
        if self.tx.send(InjectOp::FlushReleases { reply }).is_ok() {
            let _ = rx.recv();
        }
    }
}

impl Drop for InjectWorker {
    fn drop(&mut self) {
        let _ = self.tx.send(InjectOp::Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub(crate) struct WindowsInput {
    hook: Arc<HookState>,
    policy: DesktopSwitchPolicy,
    supervisor_alive: Arc<AtomicBool>,
    shutdown_signal: Arc<(Mutex<bool>, Condvar)>,
    inject_worker: Option<InjectWorker>,
    thread: Option<JoinHandle<()>>,
}

impl WindowsInput {
    pub(crate) fn start(events: Arc<CaptureQueue>) -> io::Result<Self> {
        Self::start_with_policy(events, DesktopSwitchPolicy::standalone())
    }

    #[allow(dead_code)]
    pub(crate) fn start_with_policy(
        events: Arc<CaptureQueue>,
        policy: DesktopSwitchPolicy,
    ) -> io::Result<Self> {
        let marker = 0x4d69_6f43 ^ unsafe { GetCurrentProcessId() } as usize;
        let pending_release = Arc::new(Mutex::new(PendingReleaseQueue::default()));
        let shutdown_event = ShutdownEvent::new()?;
        let inject_worker = if policy.allow_secure_desktops {
            Some(InjectWorker::start(
                marker,
                policy,
                pending_release.clone(),
            )?)
        } else {
            None
        };
        let initial_monitors = if let Some(worker) = &inject_worker {
            worker.monitors().unwrap_or_default()
        } else {
            monitor_rects()?
        };
        let edge = if policy.allow_secure_desktops {
            None // Service hosts the OLE target in its User Companion.
        } else {
            Some(crate::windows_file_drag::EdgeTargetThread::start(
                events.clone(),
            )?)
        };
        let hook = Arc::new(HookState {
            events,
            router: Mutex::new(Router::default()),
            monitors: Mutex::new(initial_monitors.into()),
            alive: AtomicBool::new(false),
            marker,
            pending_release,
            edge,
            message_window: AtomicIsize::new(0),
            policy,
            bound_desktop: Mutex::new(None),
            shutdown: AtomicBool::new(false),
            shutdown_event,
        });
        let shutdown_signal = Arc::new((Mutex::new(false), Condvar::new()));
        let supervisor_alive = Arc::new(AtomicBool::new(false));

        if !policy.allow_secure_desktops {
            let (ready, started) = sync_channel(0);
            let state = hook.clone();
            let thread = thread::Builder::new()
                .name("miocube-desktop-input".into())
                .spawn(move || {
                    run_hook_generation(state, policy, Some(ready));
                })?;
            return match started.recv_timeout(Duration::from_secs(2)) {
                Ok(Ok(())) => Ok(Self {
                    hook,
                    policy,
                    supervisor_alive,
                    shutdown_signal,
                    inject_worker: None,
                    thread: Some(thread),
                }),
                error => {
                    hook.shutdown.store(true, Ordering::Release);
                    hook.shutdown_event.signal();
                    if thread.is_finished() {
                        let _ = thread.join();
                    }
                    Err(match error {
                        Err(mpsc::RecvTimeoutError::Timeout) => io::ErrorKind::TimedOut.into(),
                        Ok(Err(error)) => error,
                        _ => io::Error::other("desktop input thread stopped during setup"),
                    })
                }
            };
        }

        let state = hook.clone();
        let sup_alive = supervisor_alive.clone();
        let sup_shutdown = shutdown_signal.clone();
        sup_alive.store(true, Ordering::Release);
        let thread = thread::Builder::new()
            .name("miocube-desktop-input-sup".into())
            .spawn(move || {
                while !state.shutdown.load(Ordering::Acquire) {
                    let started_at = Instant::now();
                    let worker_state = state.clone();
                    let child = thread::Builder::new()
                        .name("miocube-desktop-input".into())
                        .spawn(move || {
                            run_hook_generation(worker_state, policy, None);
                        });
                    match child {
                        Ok(handle) => {
                            let _ = handle.join();
                        }
                        Err(_) => {}
                    }
                    if state.shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    // Brief backoff when a hook generation exits quickly (e.g. desktop
                    // temporarily unavailable or mid-transition).
                    let backoff = if started_at.elapsed() < Duration::from_millis(50) {
                        Duration::from_millis(250)
                    } else {
                        Duration::from_millis(25)
                    };
                    let (lock, cvar) = &*sup_shutdown;
                    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if !*guard {
                        let _ = cvar.wait_timeout(guard, backoff);
                    }
                }
                sup_alive.store(false, Ordering::Release);
            })?;
        Ok(Self {
            hook,
            policy,
            supervisor_alive,
            shutdown_signal,
            inject_worker,
            thread: Some(thread),
        })
    }
}

fn run_hook_generation(
    state: Arc<HookState>,
    policy: DesktopSwitchPolicy,
    ready: Option<SyncSender<io::Result<()>>>,
) {
    // Bind to the active input desktop BEFORE creating any window or installing any hook.
    // This thread will never call `SetThreadDesktop` again; desktop transitions instead exit
    // the message loop so the supervisor spawns a fresh generation thread.
    let _binder = if policy.allow_secure_desktops {
        let mut binder = InputDesktopBinder::new(policy);
        match binder.sync() {
            Ok(result) => {
                *state
                    .bound_desktop
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(result.current);
            }
            Err(error) => {
                if let Some(ready) = ready {
                    let _ = ready.send(Err(error));
                }
                return;
            }
        }
        Some(binder)
    } else {
        None
    };

    let registration = match HookRegistration::start(state.clone(), policy) {
        Ok(registration) => registration,
        Err(error) => {
            if let Some(ready) = ready {
                let _ = ready.send(Err(error));
            }
            return;
        }
    };
    if policy.allow_secure_desktops {
        refresh_displays(&state);
    }
    state
        .message_window
        .store(registration.window as isize, Ordering::Release);
    state.alive.store(true, Ordering::Release);
    if !policy.allow_secure_desktops
        && !state
            .pending_release
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    {
        unsafe {
            SetTimer(registration.window, RELEASE_TIMER, 100, None);
        }
    }

    let proceed = ready.map_or(true, |tx| tx.send(Ok(())).is_ok());
    if proceed && !state.shutdown.load(Ordering::Acquire) {
        let shutdown_handle = state.shutdown_event.raw();
        'pump: loop {
            let mut message = MSG::default();
            while unsafe { PeekMessageW(&mut message, null_mut(), 0, 0, PM_REMOVE) } != 0 {
                if message.message == WM_QUIT {
                    break 'pump;
                }
                unsafe {
                    DispatchMessageW(&message);
                }
            }
            if state.shutdown.load(Ordering::Acquire) {
                break 'pump;
            }
            let wait = unsafe {
                MsgWaitForMultipleObjectsEx(
                    1,
                    &shutdown_handle,
                    INFINITE,
                    QS_ALLINPUT,
                    MWMO_INPUTAVAILABLE,
                )
            };
            if wait == WAIT_OBJECT_0 || wait == WAIT_FAILED {
                break 'pump;
            }
        }
    }

    state.alive.store(false, Ordering::Release);
    state.message_window.store(0, Ordering::Release);
    let shutting_down = state.shutdown.load(Ordering::Acquire) || !policy.allow_secure_desktops;
    if shutting_down {
        let mut router = state.router.lock().unwrap_or_else(|e| e.into_inner());
        router.stop_incoming(End::Closed);
        if let Some(route) = router.route.take() {
            route.cancel.end(End::Closed);
        }
        router.drag_routed = false;
    } else {
        let recycled_route = {
            let mut router = state.router.lock().unwrap_or_else(|e| e.into_inner());
            router.recycle_generation()
        };
        if let Some(route) = recycled_route {
            route.cancel.end(End::SessionLocked);
        }
    }
    state.clear_drag_edge();
    drop(registration);
    if shutting_down && interactive_for_policy(policy) {
        let mut pending = state
            .pending_release
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        pending.flush_in_order(|event| inject_event(state.marker, event));
    }
}

impl DesktopHost for WindowsInput {
    fn interactive(&self) -> bool {
        let alive = if self.policy.allow_secure_desktops {
            self.supervisor_alive.load(Ordering::Acquire)
        } else {
            self.hook.alive.load(Ordering::Acquire)
        };
        alive && interactive_for_policy(self.policy)
    }

    fn monitors(&self) -> io::Result<Vec<Rect>> {
        if let Some(worker) = &self.inject_worker {
            return worker.monitors();
        }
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
        if let Some(worker) = &self.inject_worker {
            return worker.cursor();
        }
        if !self.interactive() {
            return Err(io::Error::other("input desktop is unavailable"));
        }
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
        let left_drag = dragging
            && !router.drag_escaped
            && router.local_holds.contains(&Press::Button(Button::Left))
            && unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON)) < 0 };
        let held = can_route_presses(router.local_holds.len(), left_drag, dragging);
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
        let cleared_outgoing = {
            let mut router = self.hook.router.lock().unwrap_or_else(|e| e.into_inner());
            router.resume_local_generation(generation)
        };
        if cleared_outgoing {
            self.hook.clear_drag_edge();
        }
    }

    fn place(&self, point: Point) -> io::Result<()> {
        if !self.interactive() {
            return Err(io::Error::other("input desktop is unavailable"));
        }
        if let Some(worker) = &self.inject_worker {
            return worker.place(point);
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
        if let Some(worker) = &self.inject_worker {
            // In particular, propagate a failed bind even for relative motion.
            return worker.inject(event);
        }
        let result = inject_event(self.hook.marker, event);
        if matches!(event, Input::Motion(_)) {
            Ok(())
        } else {
            result
        }
    }

    fn release(&self, event: Input) {
        if let Some(worker) = &self.inject_worker {
            // Enqueue and inject on the desktop-bound InjectWorker thread without holding
            // `pending_release` on the caller thread, avoiding lock inversion deadlocks.
            worker.release_event(event);
            return;
        }
        let queued = {
            let mut pending = self
                .hook
                .pending_release
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            pending.release_or_queue(event, |input| self.inject(input))
        };
        if queued {
            let window = self.hook.message_window.load(Ordering::Acquire) as HWND;
            if !window.is_null() {
                unsafe {
                    PostMessageW(window, WM_RETRY_RELEASE, 0, 0);
                }
            }
        }
    }
}

impl DesktopDragHost for WindowsInput {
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

    fn arm_drag_edge(&self, cursor: Point, delta: Point) {
        let router = self.hook.router.lock().unwrap_or_else(|e| e.into_inner());
        if router.enabled
            && !router.drag_escaped
            && router.local_holds.len() == 1
            && router.local_holds.contains(&Press::Button(Button::Left))
            && let Some(edge) = &self.hook.edge
        {
            edge.arm(cursor, delta);
        }
    }

    fn clear_drag_edge(&self) {
        self.hook.clear_drag_edge();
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
        Input::Wheel { horizontal, delta } => inject_wheel(marker, horizontal, i32::from(delta)),
        Input::Motion(delta) => send_mouse(marker, MOUSEEVENTF_MOVE, 0, delta.x, delta.y),
    }
}

impl Drop for WindowsInput {
    fn drop(&mut self) {
        self.hook.shutdown.store(true, Ordering::Release);
        self.hook.shutdown_event.signal();
        {
            let (lock, cvar) = &*self.shutdown_signal;
            *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
            cvar.notify_all();
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        if let Some(worker) = &self.inject_worker {
            worker.flush_releases();
        }
    }
}

struct HookRegistration {
    mouse: HHOOK,
    keyboard: HHOOK,
    window: HWND,
    power: HPOWERNOTIFY,
    session_notifications: bool,
    desktop_poll_timer: bool,
    desktop_change: HWINEVENTHOOK,
    class_registered: bool,
    class: Vec<u16>,
    _dpi: PhysicalPixels,
}

impl HookRegistration {
    fn start(state: Arc<HookState>, policy: DesktopSwitchPolicy) -> io::Result<Self> {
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
            desktop_poll_timer: false,
            desktop_change: HWINEVENTHOOK::default(),
            class_registered: false,
            class: "MioCubeDesktopInput".encode_utf16().chain([0]).collect(),
            _dpi: PhysicalPixels::enter()?,
        };
        if !interactive_for_policy(policy) {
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
        hooks.class_registered = true;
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
        if policy.allow_secure_desktops {
            hooks.desktop_change = unsafe {
                SetWinEventHook(
                    EVENT_SYSTEM_DESKTOPSWITCH,
                    EVENT_SYSTEM_DESKTOPSWITCH,
                    None,
                    Some(desktop_changed),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT,
                )
            };
            let fallback = if hooks.desktop_change.is_invalid() {
                250
            } else {
                5000
            };
            checked(unsafe { SetTimer(hooks.window, DESKTOP_POLL_TIMER, fallback, None) } != 0)?;
            hooks.desktop_poll_timer = true;
        }
        Ok(hooks)
    }
}

// Out-of-context delivery runs on the registering message-pump thread.
// Keep binding and the existing per-dispatch authorization independent.
unsafe extern "system" fn desktop_changed(
    _: HWINEVENTHOOK,
    _: u32,
    _: windows::Win32::Foundation::HWND,
    _: i32,
    _: i32,
    _: u32,
    _: u32,
) {
    invalidate_topology();
    let _ = catch_callback(|| {
        CALLBACK.with(|slot| {
            if let Some(state) = slot.get() {
                let window = state.message_window.load(Ordering::Acquire) as HWND;
                if !window.is_null() {
                    unsafe {
                        PostMessageW(window, WM_TIMER, DESKTOP_POLL_TIMER, 0);
                    }
                }
            }
        });
    });
}

impl Drop for HookRegistration {
    fn drop(&mut self) {
        invalidate_topology();
        if !self.desktop_change.is_invalid() {
            unsafe {
                let _ = UnhookWinEvent(self.desktop_change);
            }
        }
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
                if self.desktop_poll_timer {
                    KillTimer(self.window, DESKTOP_POLL_TIMER);
                }
                if self.power != 0 {
                    UnregisterSuspendResumeNotification(self.power);
                }
                if self.session_notifications {
                    WTSUnRegisterSessionNotification(self.window);
                }
                DestroyWindow(self.window);
            }
        }
        if self.class_registered {
            unsafe {
                UnregisterClassW(self.class.as_ptr(), GetModuleHandleW(null()));
            }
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

fn keyboard_scan_code(vk_code: u32, scan_code: u32, flags: u32) -> ScanCode {
    if vk_code == u32::from(VK_PAUSE) {
        ScanCode::PAUSE
    } else if vk_code == u32::from(VK_NUMLOCK) {
        ScanCode::NUM_LOCK
    } else {
        ScanCode::from_set1(scan_code as u16, flags & LLKHF_EXTENDED != 0)
    }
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
    let scan = keyboard_scan_code(event.vkCode, event.scanCode, event.flags);
    let Some(key) = scan.physical_key() else {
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
                && (router.local_holds.is_empty() || (left_held && !router.drag_escaped))
                && router.remote_holds.is_empty()
                && previous != cursor
            {
                // The OS pointer can reach the seam via relative or absolute
                // input. Only a later OLE DragEnter identifies a held file.
                state.local_motion(&mut router, cursor, cursor.relative_to(previous), left_held);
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
        if let Some(edge) = &self.edge {
            edge.clear();
        }
    }

    fn end_local_drag(&self, input: Input) {
        let _ = self.events.push(Capture::Event {
            generation: LOCAL_DRAG_GESTURE,
            captured_at: Instant::now(),
            input,
        });
    }

    fn press(&self, press: Press, down: bool, input: Input) -> bool {
        let mut router = self.router.lock().unwrap_or_else(|e| e.into_inner());
        router.stop_incoming(End::LocalInput);
        if let Some(route) = router.cancel_drag_on_escape(press, down) {
            if let Some(route) = route {
                route.cancel.end(End::Escape);
            } else if router.enabled {
                self.end_local_drag(input);
            }
            drop(router);
            self.clear_drag_edge();
            // Let Escape reach local Explorer so its modal drag loop cancels too.
            return false;
        }
        if force_return(input, |key| router.remote_holds.contains(&Press::Key(key)))
            && let Some(route) = router.active()
        {
            route.cancel.end(End::Escape);
            router.remote_holds.insert(press);
            return true;
        }
        if press == Press::Button(Button::Left) && !down {
            router.drag_escaped = false;
            router.edge_candidate = false;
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
            if router.enabled && router.active().is_none() {
                self.end_local_drag(input);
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

    fn local_motion(&self, router: &mut Router, cursor: Point, delta: Point, left_held: bool) {
        let candidate = {
            let monitors = self.monitors.lock().unwrap_or_else(|e| e.into_inner());
            crate::desktop_input::leaving_edge(&monitors, cursor, delta).is_some_and(
                |(edge, _, _)| {
                    crate::desktop_input::leaving_edge(&monitors, cursor, edge.outward(2))
                        .is_some_and(|(actual, _, _)| actual == edge)
                },
            )
        };
        // A held gesture can jitter within the edge radius before moving
        // away. Keep forwarding its cancellation samples until button-up.
        router.edge_candidate = left_held && (candidate || router.edge_candidate);
        if candidate || router.edge_candidate {
            let _ = self.events.push(Capture::Motion {
                cursor,
                delta,
                left_held,
            });
        }
    }

    fn motion(&self, delta: Point) {
        if delta == Point::default() {
            return;
        }
        let mut router = self.router.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(route) = router.active() {
            self.send(route, Input::Motion(delta));
        } else if router.enabled
            && (router.local_holds.is_empty()
                || (router.local_holds.len() == 1
                    && !router.drag_escaped
                    && router.local_holds.contains(&Press::Button(Button::Left))))
            && router.remote_holds.is_empty()
            && let Ok(cursor) = cursor()
        {
            let left_held = !router.local_holds.is_empty();
            self.local_motion(&mut router, cursor, delta, left_held);
        }
    }
}

fn refresh_displays(state: &HookState) {
    let revision = invalidate_topology();
    let monitors = monitor_rects().unwrap_or_default();
    if revision != TOPOLOGY_REVISION.load(Ordering::Acquire) {
        return;
    }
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
    router.drag_routed = false;
    router.stop_incoming(End::DisplayChanged);
    router.edge_candidate = false;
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

const WM_RETRY_RELEASE: u32 = WM_APP + 1;
const RELEASE_TIMER: usize = 1;
const DESKTOP_POLL_TIMER: usize = 2;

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
                if state.policy.allow_secure_desktops {
                    let bound = state
                        .bound_desktop
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    if InputDesktopBinder::query_active_desktop()
                        .ok()
                        .map(|(kind, _)| kind)
                        != bound
                    {
                        unsafe { PostQuitMessage(0) };
                    }
                }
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
                invalidate_topology();
                let is_lock = message == WM_WTSSESSION_CHANGE && wparam as u32 == WTS_SESSION_LOCK;
                let reason = if message == WM_POWERBROADCAST {
                    End::Suspended
                } else {
                    End::SessionLocked
                };
                let mut router = state.router.lock().unwrap_or_else(|e| e.into_inner());
                // Locking or suspending the source machine MUST always cancel any
                // outgoing remote focus (releasing held remote inputs per
                // docs/specs/services/input.md). In service_agent mode, preserve ONLY
                // an active incoming route on WTS_SESSION_LOCK so a remote user can
                // unlock this machine via Winlogon.
                if let Some(route) = router.route.take() {
                    route.cancel.end(reason);
                }
                if !(is_lock && state.policy.allow_secure_desktops) {
                    router.stop_incoming(reason);
                }
                // Key-up may be delivered to the lock desktop. Start the next
                // local gesture with the state of the newly active desktop.
                router.local_holds.clear();
                router.remote_holds.clear();
                router.drag_routed = false;
                router.drag_escaped = false;
                router.edge_candidate = false;
                router.last_local_pointer = None;
                router.last_absolute = None;
                state.clear_drag_edge();
                if is_lock && state.policy.allow_secure_desktops {
                    unsafe { PostQuitMessage(0) };
                }
            }
        });
        return Some(1);
    }
    if message == WM_INPUT {
        if !CALLBACK.with(|slot| {
            slot.get().is_some_and(|state| {
                let router = state.router.lock().unwrap_or_else(|e| e.into_inner());
                router.enabled || router.active().is_some()
            })
        }) {
            return None;
        }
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
                && interactive_for_policy(state.policy)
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
    } else if message == WM_TIMER && wparam == DESKTOP_POLL_TIMER {
        CALLBACK.with(|slot| {
            if let Some(state) = slot.get()
                && state.policy.allow_secure_desktops
            {
                let bound = state
                    .bound_desktop
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                match InputDesktopBinder::query_active_desktop() {
                    Ok((current, _)) if bound.as_ref() != Some(&current) => {
                        if current.is_secure() {
                            let mut router = state.router.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(route) = router.route.take() {
                                route.cancel.end(End::SessionLocked);
                            }
                            router.drag_routed = false;
                        }
                        unsafe { PostQuitMessage(0) };
                    }
                    Err(_) => {
                        unsafe { PostQuitMessage(0) };
                    }
                    _ => {}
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

/// Send each UTF-16 code unit as an ordered Unicode press/release pair.
/// Never route IME text through the active physical keyboard layout.
pub(crate) fn inject_unicode(marker: usize, text: &str) -> io::Result<()> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{KEYEVENTF_KEYUP, KEYEVENTF_UNICODE};
    let mut inputs = Vec::with_capacity(text.len() * 2);
    for unit in text.encode_utf16() {
        for flags in [KEYEVENTF_UNICODE, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP] {
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: 0,
                        wScan: unit,
                        dwFlags: flags,
                        time: 0,
                        dwExtraInfo: marker,
                    },
                },
            });
        }
    }
    let written = unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            size_of::<INPUT>() as i32,
        )
    } as usize;
    if written != inputs.len() {
        if written % 2 == 1 {
            let _ = send_input(inputs[written]);
        }
        return Err(io::Error::other(
            "Windows did not insert the complete Unicode commit",
        ));
    }
    Ok(())
}

pub(crate) fn inject_wheel(marker: usize, horizontal: bool, delta: i32) -> io::Result<()> {
    let flags = if horizontal {
        MOUSEEVENTF_HWHEEL
    } else {
        MOUSEEVENTF_WHEEL
    };
    send_mouse(marker, flags, delta as u32, 0, 0)
}

#[link(name = "user32")]
unsafe extern "system" {
    fn LockWorkStation() -> i32;
}

fn send_key(marker: usize, key: PhysicalKey, down: bool) -> io::Result<()> {
    // HID Consumer Page Terminal Lock (0x0c, 0x019e) cannot be synthesized via
    // SendInput; invoke Win32 LockWorkStation() directly on press and ignore
    // release so synchronized screen-lock succeeds without killing the session.
    if key.page == 0x0c && key.usage == 0x019e {
        if down {
            let _ = unsafe { LockWorkStation() };
        }
        return Ok(());
    }
    let (vk, scan, flags) = key_send_encoding(key, down)?;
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

static TOPOLOGY_REVISION: AtomicU64 = AtomicU64::new(1);

fn invalidate_topology() -> u64 {
    TOPOLOGY_REVISION
        .fetch_add(1, Ordering::AcqRel)
        .wrapping_add(1)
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

pub(crate) fn interactive_for_policy(policy: DesktopSwitchPolicy) -> bool {
    if !policy.allow_secure_desktops {
        return default_input_desktop(unsafe { GetCurrentThreadId() });
    }
    visible_window_station() && InputDesktopBinder::query_active_desktop().is_ok()
}

fn visible_window_station() -> bool {
    let mut needed = 0;
    let mut station: USEROBJECTFLAGS = unsafe { zeroed() };
    unsafe {
        GetUserObjectInformationW(
            GetProcessWindowStation(),
            UOI_FLAGS,
            (&mut station as *mut USEROBJECTFLAGS).cast(),
            size_of::<USEROBJECTFLAGS>() as u32,
            &mut needed,
        ) != 0
            && station.dwFlags & WSF_VISIBLE as u32 != 0
    }
}

#[allow(dead_code)]
pub(crate) fn interactive() -> bool {
    interactive_for_policy(DesktopSwitchPolicy::standalone())
}

pub(crate) fn default_input_desktop(thread_id: u32) -> bool {
    if !visible_window_station() {
        return false;
    }
    let current = unsafe { GetThreadDesktop(thread_id) };
    if current.is_null() || !default_desktop(current) {
        return false;
    }
    let desktop = unsafe { OpenInputDesktop(0, 0, DESKTOP_READOBJECTS) };
    if desktop.is_null() {
        return false;
    }
    let active = default_desktop(desktop);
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

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE,
    };

    #[test]
    fn numlock_scan_code_maps_both_capture_and_extended_send_input() {
        let extended_scan = keyboard_scan_code(u32::from(VK_NUMLOCK), 0x45, LLKHF_EXTENDED);
        let key = extended_scan
            .physical_key()
            .expect("NumLock with LLKHF_EXTENDED must map");
        assert_eq!(
            key,
            PhysicalKey {
                page: 7,
                usage: 0x53
            }
        );

        let non_extended_scan = keyboard_scan_code(u32::from(VK_NUMLOCK), 0x45, 0);
        assert_eq!(non_extended_scan.physical_key(), Some(key));

        let (vk, scan, flags) = key_send_encoding(key, true).unwrap();
        assert_eq!(vk, 0);
        assert_eq!(scan, 0x45);
        assert_eq!(flags, KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY);

        let pause_scan = keyboard_scan_code(u32::from(VK_PAUSE), 0x45, 0);
        let pause_key = pause_scan
            .physical_key()
            .expect("Pause must remain distinct from NumLock");
        assert_eq!(
            pause_key,
            PhysicalKey {
                page: 7,
                usage: 0x48
            }
        );
        let (pause_vk, pause_wscan, pause_flags) = key_send_encoding(pause_key, true).unwrap();
        assert_eq!(pause_vk, VK_PAUSE);
        assert_eq!(pause_wscan, 0);
        assert_eq!(pause_flags, 0);
    }

    #[test]
    fn hook_media_key_preserves_consumer_page_and_extended_release() {
        let mute = keyboard_scan_code(0, 0x20, LLKHF_EXTENDED)
            .physical_key()
            .unwrap();
        assert_eq!(
            mute,
            PhysicalKey {
                page: 0x0c,
                usage: 0xe2
            }
        );
        assert_eq!(
            key_send_encoding(mute, false).unwrap(),
            (
                0,
                0x20,
                KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP
            )
        );
    }

    #[test]
    fn pre_route_escape_disarms_the_held_left_gesture() {
        let escape = Press::Key(PhysicalKey {
            page: 7,
            usage: 0x29,
        });
        let mut router = Router::default();
        assert!(router.cancel_drag_on_escape(escape, true).is_none());
        router.local_holds.insert(Press::Button(Button::Left));
        assert!(matches!(
            router.cancel_drag_on_escape(escape, true),
            Some(None)
        ));
        router.local_holds.remove(&escape);
        assert!(
            router.drag_escaped,
            "Escape key-up must not rearm the same grab"
        );
        router.recycle_generation();
        assert!(!router.drag_escaped);
    }

    #[test]
    fn drag_escape_and_recycle_clear_drag_routed_without_trapping_escape() {
        let esc = Press::Key(PhysicalKey {
            page: 7,
            usage: 0x29,
        });
        let left = Press::Button(Button::Left);

        let mut router = Router {
            enabled: true,
            drag_routed: true,
            ..Router::default()
        };
        router.local_holds.insert(left);

        assert!(router.cancel_drag_on_escape(esc, true).is_some());
        assert!(!router.drag_routed);
        assert!(router.local_holds.contains(&esc));
        assert!(!router.remote_holds.contains(&esc));

        // Recycling clears holds, drag state, and pointer anchors together.
        router.drag_routed = true;
        router.remote_holds.insert(esc);
        router.last_local_pointer = Some(Point::new(10, 20));
        let _ = router.recycle_generation();
        assert!(!router.drag_routed);
        assert!(router.local_holds.is_empty());
        assert!(router.remote_holds.is_empty());
        assert!(router.last_local_pointer.is_none());
        assert!(router.last_absolute.is_none());
    }
}

//! A single selection owner per session. Only MIME names cross the observation
//! path. Source reads and remote renders enter through different queues.
use crate::{
    clipboard::{
        ClipboardCapability, ClipboardError as Error, Format, HostRevision, MAX_TEXT_BYTES,
        OPERATION_TIMEOUT,
    },
    linux_desktop_session::{Library, SessionKind, session_kind},
    system_clipboard::{DelayedEntry, RenderRequest, Snapshot, SourceRead},
};
use std::{
    collections::HashMap,
    ffi::{CStr, OsString, c_int, c_ulong, c_void},
    future::Future,
    io::{Read, Write},
    os::{fd::AsRawFd, unix::net::UnixStream},
    path::PathBuf,
    ptr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc as channel,
    },
    task::{Context, Poll, Wake, Waker},
    thread,
    time::{Duration, Instant},
};
use tokio::sync::{Notify, mpsc, oneshot, watch};

const TEXT: Format = Format::PlainUtf8;
const MIME: &str = "text/plain;charset=utf-8";
const ORIGIN: &str = "application/x-miocube-origin";
const PRIVATE: &[&str] = &[
    ORIGIN,
    "MioCubeLocalOnlySecret",
    "ExcludeClipboardContentFromMonitorProcessing",
    "application/x-miocube-local-only-secret",
    "x-kde-passwordManagerHint",
    "application/x-keepassxc",
    "application/x-kde-passwordmanagerhint",
];
#[cfg(test)]
const TICK: Duration = Duration::from_millis(8);
const MAX_PENDING: usize = 16;
type Reply<T> = oneshot::Sender<Result<T, Error>>;
type Outcome = Arc<dyn Fn(Result<(), Error>) + Send + Sync>;

trait Desktop {
    fn name(&self) -> &'static str;
    fn pump(&mut self, relay: &mut Relay) -> Result<bool, Error>;
    fn interests(&self, wait: &mut Wait);
    fn install_if_current(
        &mut self,
        relay: &mut Relay,
        entry: Arc<DelayedEntry>,
        expected: HostRevision,
    ) -> Result<(), Error> {
        if relay.changes.borrow().revision != expected {
            return Err(Error::SnapshotChanged);
        }
        self.install(relay, entry)
    }
    fn install(&mut self, relay: &mut Relay, entry: Arc<DelayedEntry>) -> Result<(), Error>;
    fn read(&mut self, relay: &Relay, request: SourceRead, reply: Reply<Vec<u8>>);
    fn release(&mut self);
}

fn open(kind: SessionKind) -> Result<Box<dyn Desktop>, &'static str> {
    match kind {
        SessionKind::Headless => Err("linux_no_display"),
        SessionKind::X11 => Ok(Box::new(x11::X11::open()?)),
        SessionKind::Wayland => Ok(Box::new(wayland::Wayland::open()?)),
    }
}

#[derive(PartialEq)]
struct DisplayKey {
    kind: SessionKind,
    session: [Option<OsString>; 6],
    epoch: u64,
}

static DISPLAY_EPOCH: AtomicU64 = AtomicU64::new(0);

pub fn capability() -> ClipboardCapability {
    // All inventory callers share one probe. Never reuse it across a
    // display/session change, a relay disconnect, or a failed start.
    static CACHE: Mutex<Option<(DisplayKey, Instant, ClipboardCapability)>> = Mutex::new(None);
    let key = DisplayKey {
        kind: session_kind(),
        session: [
            "DISPLAY",
            "XAUTHORITY",
            "WAYLAND_DISPLAY",
            "XDG_RUNTIME_DIR",
            "XDG_SESSION_TYPE",
            "XDG_SESSION_ID",
        ]
        .map(std::env::var_os),
        epoch: DISPLAY_EPOCH.load(Ordering::Acquire),
    };
    let mut cache = CACHE.lock().unwrap();
    if let Some((saved, until, result)) = cache.as_ref()
        && saved == &key
        && Instant::now() < *until
    {
        return result.clone();
    }
    let result = probe(key.kind);
    let retry = Duration::from_secs(if result.read { 30 } else { 5 });
    *cache = Some((key, Instant::now() + retry, result.clone()));
    result
}

fn probe(kind: SessionKind) -> ClipboardCapability {
    if kind == SessionKind::Headless {
        return ClipboardCapability::unavailable("linux", "linux_no_display");
    }
    static PROBE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    let Ok(permit) = PROBE.try_acquire() else {
        return ClipboardCapability::unavailable("linux", "desktop_probe_timeout");
    };
    let (tx, rx) = channel::sync_channel(1);
    let worker = thread::Builder::new()
        .name("clipboard-probe".into())
        .spawn(move || {
            let result = if kind == SessionKind::X11 {
                x11::X11::connect(true).map(|_| "x11-xfixes")
            } else {
                open(kind).map(|d| d.name())
            };
            drop(permit);
            let _ = tx.send(result);
        });
    if worker.is_err() {
        return ClipboardCapability::unavailable("linux", "probe_thread_failed");
    }
    match rx.recv_timeout(Duration::from_secs(2)) {
        Ok(Ok(name)) => ClipboardCapability::available(name),
        Ok(Err(reason)) => ClipboardCapability::unavailable("linux", reason),
        Err(_) => ClipboardCapability::unavailable("linux", "desktop_probe_timeout"),
    }
}

#[derive(Default)]
struct Wait {
    fds: Vec<libc::pollfd>,
    until: Option<Instant>,
}

impl Wait {
    fn add(&mut self, fd: c_int, events: libc::c_short) {
        self.fds.push(libc::pollfd {
            fd,
            events,
            revents: 0,
        });
    }

    fn deadline(&mut self, at: Instant) {
        self.until = Some(self.until.map_or(at, |old| old.min(at)));
    }

    fn block(&mut self) -> Result<(), Error> {
        loop {
            let timeout = self.until.map_or(-1, |at| {
                at.saturating_duration_since(Instant::now())
                    .as_nanos()
                    .div_ceil(1_000_000)
                    .min(c_int::MAX as u128) as c_int
            });
            // All descriptors belong to this thread and outlive the poll.
            let n = unsafe { libc::poll(self.fds.as_mut_ptr(), self.fds.len() as _, timeout) };
            if n >= 0 {
                return Ok(());
            }
            if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                return Err(Error::Stopped);
            }
        }
    }
}

struct Signal(UnixStream);

impl Signal {
    fn notify(&self) {
        // A full nonblocking socket already has an outstanding wake.
        let _ = (&self.0).write_all(&[1]);
    }

    fn stop(&self) {
        let _ = self.0.shutdown(std::net::Shutdown::Write);
    }
}

impl Wake for Signal {
    fn wake(self: Arc<Self>) {
        self.notify();
    }
}

enum Command {
    Read(SourceRead, Reply<Vec<u8>>),
    Install(Arc<DelayedEntry>, HostRevision, Reply<()>),
}

pub(crate) struct RelayHost {
    commands: channel::SyncSender<Command>,
    signal: Arc<Signal>,
    changes: watch::Receiver<Snapshot>,
    backend: &'static str,
}

impl Drop for RelayHost {
    fn drop(&mut self) {
        self.signal.stop();
    }
}

impl RelayHost {
    pub fn start(
        requests: mpsc::Sender<RenderRequest>,
        _: Arc<Notify>,
        rendered: Outcome,
    ) -> Result<(Arc<Self>, watch::Receiver<Snapshot>), Error> {
        Self::start_on(session_kind(), requests, rendered)
    }

    fn start_on(
        kind: SessionKind,
        requests: mpsc::Sender<RenderRequest>,
        rendered: Outcome,
    ) -> Result<(Arc<Self>, watch::Receiver<Snapshot>), Error> {
        let (ready, startup) = channel::sync_channel(1);
        Self::launch(kind, requests, rendered, move |host| {
            ready.send(host).is_ok()
        })?;
        startup
            .recv_timeout(Duration::from_secs(3))
            .map_err(|_| Error::Unavailable)
    }

    pub(crate) async fn start_async(
        requests: mpsc::Sender<RenderRequest>,
        rendered: Outcome,
    ) -> Result<(Arc<Self>, watch::Receiver<Snapshot>), Error> {
        let (ready, startup) = oneshot::channel();
        Self::launch(session_kind(), requests, rendered, move |host| {
            ready.send(host).is_ok()
        })?;
        tokio::time::timeout(Duration::from_secs(3), startup)
            .await
            .map_err(|_| Error::Unavailable)?
            .map_err(|_| Error::Unavailable)
    }

    fn launch(
        kind: SessionKind,
        requests: mpsc::Sender<RenderRequest>,
        rendered: Outcome,
        ready: impl FnOnce((Arc<Self>, watch::Receiver<Snapshot>)) -> bool + Send + 'static,
    ) -> Result<(), Error> {
        static OPEN: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
        let permit = OPEN.try_acquire().map_err(|_| Error::Busy)?;
        let (mut events, signal) = UnixStream::pair().map_err(|_| Error::Unavailable)?;
        events
            .set_nonblocking(true)
            .map_err(|_| Error::Unavailable)?;
        signal
            .set_nonblocking(true)
            .map_err(|_| Error::Unavailable)?;
        let signal = Arc::new(Signal(signal));
        let waker = Waker::from(signal.clone());
        let (commands, rx) = channel::sync_channel(MAX_PENDING);
        let (changes, snapshots) = watch::channel(Snapshot {
            revision: HostRevision(0),
            formats: vec![],
            owned: false,
        });
        thread::Builder::new()
            .name("miocube-clipboard".into())
            .spawn(move || {
                let Ok(mut desktop) = open(kind) else {
                    DISPLAY_EPOCH.fetch_add(1, Ordering::Release);
                    return;
                };
                let mut relay = Relay {
                    waker,
                    changes,
                    requests,
                    rendered,
                    entry: None,
                };
                let host = Arc::new(Self {
                    commands,
                    signal,
                    changes: snapshots.clone(),
                    backend: desktop.name(),
                });
                drop(permit);
                // Closing the readiness receiver owns cancellation. A late
                // desktop never enters the loop or publishes a snapshot.
                if !ready((host, snapshots)) {
                    return;
                }
                loop {
                    // Drain before inspecting queues, so a racing send is
                    // either observed below or remains readable at poll.
                    match events.read(&mut [0; 256]) {
                        Ok(0) => break,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(e) if e.kind() != std::io::ErrorKind::WouldBlock => break,
                        _ => {}
                    }
                    let Ok(more) = desktop.pump(&mut relay) else {
                        break;
                    };
                    if relay
                        .entry
                        .as_ref()
                        .is_some_and(|e| e.apply(|| Ok(())).is_err())
                    {
                        desktop.release();
                        relay.change(None, false);
                        continue;
                    }
                    match rx.try_recv() {
                        Err(channel::TryRecvError::Disconnected) => break,
                        Err(channel::TryRecvError::Empty) if !more => {
                            let mut wait = Wait::default();
                            wait.add(events.as_raw_fd(), libc::POLLIN);
                            // Keep the cancellation waiter registered for the
                            // entire poll, including a superseded installation.
                            let mut retired = relay.entry.as_ref().map(|entry| {
                                wait.deadline(entry.deadline());
                                Box::pin(entry.cancel.cancelled())
                            });
                            if let Some(retired) = &mut retired
                                && retired
                                    .as_mut()
                                    .poll(&mut Context::from_waker(&relay.waker))
                                    .is_ready()
                            {
                                continue;
                            }
                            desktop.interests(&mut wait);
                            if wait.block().is_err() {
                                break;
                            }
                        }
                        Ok(Command::Read(request, reply)) if !reply.is_closed() => {
                            if let Err(error) = relay.check(&request) {
                                let _ = reply.send(Err(error));
                            } else {
                                desktop.read(&relay, request, reply);
                            }
                        }
                        Ok(Command::Install(entry, expected, reply)) if !reply.is_closed() => {
                            let result = desktop.install_if_current(&mut relay, entry, expected);
                            let _ = reply.send(result);
                        }
                        _ => {}
                    }
                }
                DISPLAY_EPOCH.fetch_add(1, Ordering::Release);
                // Disconnecting our private display releases only our own sources.
                if let Some(entry) = relay.entry.take() {
                    entry.detach();
                }
            })
            .map_err(|_| Error::Unavailable)?;
        Ok(())
    }

    pub fn observed(&self) -> Snapshot {
        self.changes.borrow().clone()
    }
    pub fn still_current(&self, revision: HostRevision) -> bool {
        let current = self.changes.borrow();
        !current.owned && current.revision == revision && self.unavailable_reason().is_none()
    }
    pub fn unavailable_reason(&self) -> Option<&'static str> {
        self.changes
            .has_changed()
            .err()
            .map(|_| "desktop_session_disconnected")
    }
    pub fn capability(&self) -> ClipboardCapability {
        match self.unavailable_reason() {
            None => ClipboardCapability::available(self.backend),
            Some(reason) => ClipboardCapability::unavailable(self.backend, reason),
        }
    }
    pub fn formats(&self) -> Vec<Format> {
        vec![TEXT]
    }
    pub async fn read_file_roots(&self, _: HostRevision) -> Result<Vec<PathBuf>, Error> {
        Err(Error::Unsupported)
    }
    async fn call<T>(&self, make: impl FnOnce(Reply<T>) -> Command) -> Result<T, Error> {
        let (tx, rx) = oneshot::channel();
        self.commands.try_send(make(tx)).map_err(|e| match e {
            channel::TrySendError::Full(_) => Error::Busy,
            channel::TrySendError::Disconnected(_) => Error::Stopped,
        })?;
        self.signal.notify();
        tokio::time::timeout(OPERATION_TIMEOUT, rx)
            .await
            .map_err(|_| Error::Busy)?
            .map_err(|_| Error::Stopped)?
    }
    pub async fn read_if_current(&self, request: SourceRead) -> Result<Vec<u8>, Error> {
        self.call(|reply| Command::Read(request, reply)).await
    }
    pub async fn install_delayed(
        &self,
        entry: Arc<DelayedEntry>,
        expected: HostRevision,
        formats: Vec<Format>,
    ) -> Result<(), Error> {
        if !formats.contains(&TEXT) {
            return Err(Error::Unsupported);
        }
        self.call(|reply| Command::Install(entry, expected, reply))
            .await
    }
    pub fn clear_retired(&self) {
        self.signal.notify();
    }
    pub async fn close(&self) {
        let mut changes = self.changes.clone();
        let _ = tokio::time::timeout(OPERATION_TIMEOUT, async {
            self.signal.stop();
            while changes.changed().await.is_ok() {}
        })
        .await;
    }
}

struct Relay {
    waker: Waker,
    changes: watch::Sender<Snapshot>,
    requests: mpsc::Sender<RenderRequest>,
    rendered: Outcome,
    entry: Option<Arc<DelayedEntry>>,
}

impl Relay {
    fn change(&mut self, entry: Option<Arc<DelayedEntry>>, text: bool) {
        if let Some(old) = self.entry.take() {
            old.detach();
        }
        self.entry = entry;
        self.changes.send_modify(|s| {
            s.revision.0 = s.revision.0.wrapping_add(1);
            s.owned = self.entry.is_some();
            s.formats = if text { vec![TEXT] } else { vec![] };
        });
    }

    fn check(&self, read: &SourceRead) -> Result<(), Error> {
        read.authorize()?;
        let current = self.changes.borrow();
        if current.owned || current.revision != read.revision {
            return Err(Error::SnapshotChanged);
        }
        if read.format != TEXT || !current.formats.contains(&TEXT) {
            return Err(Error::Unsupported);
        }
        Ok(())
    }

    fn render(&self) -> Result<Render, Error> {
        let entry = self.entry.clone().ok_or(Error::Gone)?;
        let (reply, result) = oneshot::channel();
        let deadline = entry.deadline().min(Instant::now() + OPERATION_TIMEOUT);
        entry.apply(|| {
            self.requests
                .try_send(RenderRequest::Format {
                    entry: entry.clone(),
                    format: TEXT,
                    retained: false,
                    deadline,
                    reply,
                })
                .map_err(|_| Error::Busy)
        })?;
        Ok(Render {
            waker: self.waker.clone(),
            entry,
            deadline,
            result,
        })
    }
}

struct Render {
    waker: Waker,
    entry: Arc<DelayedEntry>,
    deadline: Instant,
    result: oneshot::Receiver<Result<Vec<u8>, Error>>,
}

impl Render {
    fn poll(&mut self) -> Option<Result<Vec<u8>, Error>> {
        if Instant::now() >= self.deadline || self.entry.cancel.is_cancelled() {
            return Some(Err(Error::Gone));
        }
        let mut cx = Context::from_waker(&self.waker);
        match std::pin::Pin::new(&mut self.result).poll(&mut cx) {
            Poll::Ready(Ok(body)) => Some(body.and_then(|bytes| {
                TEXT.validate_body(&bytes)?;
                Ok(bytes)
            })),
            Poll::Pending => None,
            Poll::Ready(Err(_)) => Some(Err(Error::Stopped)),
        }
    }
}

mod x11 {
    use super::*;
    type Display = *mut c_void;
    type Connection = *mut c_void;
    type Atom = u32;
    type Window = u32;

    // Xlib opens the authenticated display and subscribes to XFixes. Use its
    // XCB queue after handoff: a requestor disappearing mid-INCR must not hit
    // Xlib's fatal default BadWindow handler or change GTK's error handler.
    #[repr(C)]
    struct Cookie {
        sequence: u32,
    }
    type ReplyFn = unsafe extern "C" fn(Connection, Cookie, *mut *mut c_void) -> *mut u32;

    macro_rules! symbol {
        ($lib:expr, $name:literal, $ty:ty) => {{
            let p = $lib.symbol($name).ok_or("x11_symbol_missing")?;
            unsafe { std::mem::transmute::<*mut c_void, $ty>(p) }
        }};
    }

    struct Api {
        fd: unsafe extern "C" fn(Connection) -> c_int,
        next: unsafe extern "C" fn(Connection) -> *mut u32,
        error: unsafe extern "C" fn(Connection) -> c_int,
        flush: unsafe extern "C" fn(Connection) -> c_int,
        owner: unsafe extern "C" fn(Connection, Atom) -> Cookie,
        owner_reply: ReplyFn,
        claim: unsafe extern "C" fn(Connection, Window, Atom, u32) -> Cookie,
        convert: unsafe extern "C" fn(Connection, Window, Atom, Atom, Atom, u32) -> Cookie,
        get: unsafe extern "C" fn(Connection, u8, Window, Atom, Atom, u32, u32) -> Cookie,
        property_reply: ReplyFn,
        put: unsafe extern "C" fn(
            Connection,
            u8,
            Window,
            Atom,
            Atom,
            u8,
            u32,
            *const c_void,
        ) -> Cookie,
        select: unsafe extern "C" fn(Connection, Window, u32, *const c_void) -> Cookie,
        send: unsafe extern "C" fn(Connection, u8, Window, u32, *const u8) -> Cookie,
        grab: unsafe extern "C" fn(Connection) -> Cookie,
        ungrab: unsafe extern "C" fn(Connection) -> Cookie,
        next_id: unsafe extern "C" fn(Connection) -> Window,
        create: unsafe extern "C" fn(
            Connection,
            u8,
            Window,
            Window,
            i16,
            i16,
            u16,
            u16,
            u16,
            u16,
            u32,
            u32,
            *const c_void,
        ) -> Cookie,
        destroy: unsafe extern "C" fn(Connection, Window) -> Cookie,
        _libs: [Library; 4],
    }

    struct Handle {
        display: Display,
        close: unsafe extern "C" fn(Display) -> c_int,
        connection: Connection,
        error: unsafe extern "C" fn(Connection) -> c_int,
    }
    impl Drop for Handle {
        fn drop(&mut self) {
            // XCloseDisplay performs a final synchronous round trip. Xlib's
            // fatal I/O handler must not terminate the daemon after logout.
            if self.connection.is_null() || unsafe { (self.error)(self.connection) } == 0 {
                unsafe {
                    (self.close)(self.display);
                }
            }
        }
    }

    const CHUNK: usize = 32 * 1024;
    const PROPERTY_CHANGE: u32 = 1 << 22;
    const ATOM: Atom = 4;
    const STRING: Atom = 31;
    const SELECTION_REQUEST: u8 = 30;
    const SELECTION_NOTIFY: u8 = 31;
    const PROPERTY_NOTIFY: u8 = 28;
    type Event = [u32; 8];

    pub(super) struct X11 {
        _handle: Handle,
        api: Api,
        conn: Connection,
        window: Window,
        fixes: u8,
        clip: Atom,
        targets: Atom,
        text: [Atom; 3],
        incr: Atom,
        private: Vec<Atom>,
        property: Atom,
        owner: Window,
        stamp: u32,
        target: Option<Atom>,
        incoming: HashMap<Window, Incoming>,
        renders: Vec<(Event, Render)>,
        outgoing: HashMap<(Window, Atom), Outgoing>,
    }

    struct Incoming {
        target: Atom,
        deadline: Instant,
        body: Option<Vec<u8>>,
        read: Option<(SourceRead, Reply<Vec<u8>>)>,
    }
    struct Outgoing {
        entry: Arc<DelayedEntry>,
        target: Atom,
        bytes: Vec<u8>,
        offset: usize,
        deadline: Instant,
    }

    impl Outgoing {
        fn next(&mut self) -> &[u8] {
            let start = self.offset;
            self.offset = (start + CHUNK).min(self.bytes.len());
            &self.bytes[start..self.offset]
        }
    }

    impl X11 {
        pub(super) fn open() -> Result<Self, &'static str> {
            Self::connect(false)?.ok_or("x11_initialization_failed")
        }

        pub(super) fn connect(probe_only: bool) -> Result<Option<Self>, &'static str> {
            let x = Library::open("libX11.so.6").ok_or("libX11.so.6_missing")?;
            let f = Library::open("libXfixes.so.3").ok_or("libXfixes.so.3_missing")?;
            let b = Library::open("libX11-xcb.so.1").ok_or("libX11-xcb.so.1_missing")?;
            let c = Library::open("libxcb.so.1").ok_or("libxcb.so.1_missing")?;
            let open = symbol!(
                x,
                c"XOpenDisplay",
                unsafe extern "C" fn(*const libc::c_char) -> Display
            );
            let close = symbol!(x, c"XCloseDisplay", unsafe extern "C" fn(Display) -> c_int);
            let root = symbol!(
                x,
                c"XDefaultRootWindow",
                unsafe extern "C" fn(Display) -> c_ulong
            );
            let create = symbol!(
                x,
                c"XCreateSimpleWindow",
                unsafe extern "C" fn(
                    Display,
                    c_ulong,
                    c_int,
                    c_int,
                    u32,
                    u32,
                    u32,
                    c_ulong,
                    c_ulong,
                ) -> c_ulong
            );
            let intern = symbol!(
                x,
                c"XInternAtom",
                unsafe extern "C" fn(Display, *const libc::c_char, c_int) -> c_ulong
            );
            let sync = symbol!(x, c"XSync", unsafe extern "C" fn(Display, c_int) -> c_int);
            let query = symbol!(
                f,
                c"XFixesQueryExtension",
                unsafe extern "C" fn(Display, *mut c_int, *mut c_int) -> c_int
            );
            let select = symbol!(
                f,
                c"XFixesSelectSelectionInput",
                unsafe extern "C" fn(Display, c_ulong, c_ulong, c_ulong)
            );
            let xcb = symbol!(
                b,
                c"XGetXCBConnection",
                unsafe extern "C" fn(Display) -> Connection
            );
            let handoff = symbol!(
                b,
                c"XSetEventQueueOwner",
                unsafe extern "C" fn(Display, c_int)
            );
            let api = Api {
                fd: symbol!(
                    c,
                    c"xcb_get_file_descriptor",
                    unsafe extern "C" fn(Connection) -> c_int
                ),
                next: symbol!(
                    c,
                    c"xcb_poll_for_event",
                    unsafe extern "C" fn(Connection) -> *mut u32
                ),
                error: symbol!(
                    c,
                    c"xcb_connection_has_error",
                    unsafe extern "C" fn(Connection) -> c_int
                ),
                flush: symbol!(c, c"xcb_flush", unsafe extern "C" fn(Connection) -> c_int),
                owner: symbol!(
                    c,
                    c"xcb_get_selection_owner",
                    unsafe extern "C" fn(Connection, Atom) -> Cookie
                ),
                owner_reply: symbol!(c, c"xcb_get_selection_owner_reply", ReplyFn),
                claim: symbol!(
                    c,
                    c"xcb_set_selection_owner",
                    unsafe extern "C" fn(Connection, Window, Atom, u32) -> Cookie
                ),
                convert: symbol!(
                    c,
                    c"xcb_convert_selection",
                    unsafe extern "C" fn(Connection, Window, Atom, Atom, Atom, u32) -> Cookie
                ),
                get: symbol!(
                    c,
                    c"xcb_get_property",
                    unsafe extern "C" fn(Connection, u8, Window, Atom, Atom, u32, u32) -> Cookie
                ),
                property_reply: symbol!(c, c"xcb_get_property_reply", ReplyFn),
                put: symbol!(
                    c,
                    c"xcb_change_property",
                    unsafe extern "C" fn(
                        Connection,
                        u8,
                        Window,
                        Atom,
                        Atom,
                        u8,
                        u32,
                        *const c_void,
                    ) -> Cookie
                ),
                select: symbol!(
                    c,
                    c"xcb_change_window_attributes",
                    unsafe extern "C" fn(Connection, Window, u32, *const c_void) -> Cookie
                ),
                send: symbol!(
                    c,
                    c"xcb_send_event",
                    unsafe extern "C" fn(Connection, u8, Window, u32, *const u8) -> Cookie
                ),
                grab: symbol!(
                    c,
                    c"xcb_grab_server",
                    unsafe extern "C" fn(Connection) -> Cookie
                ),
                ungrab: symbol!(
                    c,
                    c"xcb_ungrab_server",
                    unsafe extern "C" fn(Connection) -> Cookie
                ),
                next_id: symbol!(
                    c,
                    c"xcb_generate_id",
                    unsafe extern "C" fn(Connection) -> Window
                ),
                create: symbol!(
                    c,
                    c"xcb_create_window",
                    unsafe extern "C" fn(
                        Connection,
                        u8,
                        Window,
                        Window,
                        i16,
                        i16,
                        u16,
                        u16,
                        u16,
                        u16,
                        u32,
                        u32,
                        *const c_void,
                    ) -> Cookie
                ),
                destroy: symbol!(
                    c,
                    c"xcb_destroy_window",
                    unsafe extern "C" fn(Connection, Window) -> Cookie
                ),
                _libs: [x, f, b, c],
            };
            let d = unsafe { open(ptr::null()) };
            if d.is_null() {
                return Err("x11_display_unreachable");
            }
            let connection = unsafe { xcb(d) };
            let handle = Handle {
                display: d,
                close,
                connection,
                error: api.error,
            };
            let (mut base, mut error) = (0, 0);
            if unsafe { query(d, &mut base, &mut error) } == 0 {
                return Err("xfixes_unavailable");
            }
            if connection.is_null() {
                return Err("x11_xcb_unavailable");
            }
            if probe_only {
                // Do not create a window, intern atoms or inspect the current
                // owner during a read-only capability probe.
                return Ok(None);
            }
            let window = unsafe { create(d, root(d), 0, 0, 1, 1, 0, 0, 0) };
            let atom = |name: &str| {
                let name = std::ffi::CString::new(name).map_err(|_| "invalid_atom")?;
                let id = unsafe { intern(d, name.as_ptr(), 0) } as u32;
                (id != 0).then_some(id).ok_or("x11_atom_unavailable")
            };
            let clip = atom("CLIPBOARD")?;
            let private = PRIVATE
                .iter()
                .map(|s| atom(s))
                .collect::<Result<Vec<_>, _>>()?;
            let targets = atom("TARGETS")?;
            let text = [atom("UTF8_STRING")?, atom(MIME)?, STRING];
            let incr = atom("INCR")?;
            let property = atom("_MIOCUBE_SELECTION")?;
            unsafe {
                handoff(d, 1);
                select(d, window, clip.into(), 7);
                sync(d, 0);
            }
            let mut desktop = Self {
                _handle: handle,
                api,
                conn: connection,
                window: window as u32,
                fixes: base as u8,
                clip,
                targets,
                text,
                incr,
                private,
                property,
                owner: 0,
                stamp: 0,
                target: None,
                incoming: HashMap::new(),
                renders: vec![],
                outgoing: HashMap::new(),
            };
            desktop.owner = desktop.current_owner().ok_or("x11_owner_query_failed")?;
            Ok(Some(desktop))
        }

        fn current_owner(&self) -> Option<Window> {
            unsafe {
                let seq = (self.api.owner)(self.conn, self.clip);
                let p = (self.api.owner_reply)(self.conn, seq, ptr::null_mut());
                if p.is_null() {
                    return None;
                }
                let owner = *p.add(2);
                libc::free(p.cast());
                Some(owner)
            }
        }

        fn replace_owner(&self, expected: Window, new: Window) -> bool {
            // Atomic with respect to other X clients. No network rendering,
            // callbacks or application locks while the server is grabbed.
            unsafe {
                (self.api.grab)(self.conn);
            }
            let matches = self.current_owner() == Some(expected);
            unsafe {
                if matches {
                    (self.api.claim)(self.conn, new, self.clip, 0);
                }
                (self.api.ungrab)(self.conn);
                (self.api.flush)(self.conn);
            }
            matches && self.current_owner() == Some(new)
        }

        fn convert(&mut self, target: Atom, read: Option<(SourceRead, Reply<Vec<u8>>)>) {
            // Fresh requestor isolates late SelectionNotify/INCR from old copies.
            let window = unsafe { (self.api.next_id)(self.conn) };
            unsafe {
                (self.api.create)(
                    self.conn,
                    0,
                    window,
                    self.window,
                    0,
                    0,
                    1,
                    1,
                    0,
                    0,
                    0,
                    1 << 11,
                    ptr::from_ref(&PROPERTY_CHANGE).cast(),
                );
                (self.api.convert)(
                    self.conn,
                    window,
                    self.clip,
                    target,
                    self.property,
                    self.stamp,
                );
            }
            self.incoming.insert(
                window,
                Incoming {
                    target,
                    read,
                    deadline: Instant::now() + OPERATION_TIMEOUT,
                    body: None,
                },
            );
        }

        fn property(&self, window: Window) -> Result<(Atom, u8, Vec<u8>), Error> {
            unsafe {
                let seq = (self.api.get)(
                    self.conn,
                    1,
                    window,
                    self.property,
                    0,
                    0,
                    (MAX_TEXT_BYTES / 4) as u32,
                );
                let p = (self.api.property_reply)(self.conn, seq, ptr::null_mut());
                if p.is_null() {
                    return Err(Error::Read);
                }
                // XCB reply: fixed 32-byte header, followed by length words.
                let format = *p.cast::<u8>().add(1);
                let len = (*p.add(4) as usize).saturating_mul(usize::from(format) / 8);
                let result = if *p.add(3) != 0
                    || len > MAX_TEXT_BYTES
                    || len.div_ceil(4) > *p.add(1) as usize
                {
                    Err(Error::TooLarge)
                } else {
                    Ok((
                        *p.add(2),
                        format,
                        std::slice::from_raw_parts(p.add(8).cast(), len).to_vec(),
                    ))
                };
                libc::free(p.cast());
                result
            }
        }

        fn finish(&mut self, relay: &mut Relay, window: Window, mut transfer: Incoming, ok: bool) {
            let result = (|| {
                if !ok {
                    return Err(Error::Read);
                }
                let (ty, format, bytes) = self.property(window)?;
                if ty == self.incr && format == 32 && transfer.body.is_none() && bytes.len() == 4 {
                    transfer.body = Some(Vec::new());
                    return Ok(None);
                }
                let targets = transfer.target == self.targets;
                if (targets && (ty != ATOM || format != 32))
                    || (!targets && (ty != transfer.target || format != 8))
                {
                    return Err(Error::Protocol);
                }
                if let Some(body) = &mut transfer.body {
                    if body.len() + bytes.len() > MAX_TEXT_BYTES {
                        return Err(Error::TooLarge);
                    }
                    if !bytes.is_empty() {
                        body.extend(bytes);
                        return Ok(None);
                    }
                }
                if self.current_owner() != Some(self.owner) {
                    return Err(Error::SnapshotChanged);
                }
                Ok(Some(transfer.body.take().unwrap_or(bytes)))
            })();
            if matches!(result, Ok(None)) {
                self.incoming.insert(window, transfer);
                return;
            }
            unsafe {
                (self.api.destroy)(self.conn, window);
            }
            let bytes = result.and_then(|v| v.ok_or(Error::Read));
            if let Some((request, reply)) = transfer.read {
                let _ = reply.send(bytes.and_then(|body| {
                    relay.check(&request)?;
                    let bytes = if transfer.target == STRING {
                        body.into_iter()
                            .map(char::from)
                            .collect::<String>()
                            .into_bytes()
                    } else {
                        body
                    };
                    TEXT.validate_body(&bytes)?;
                    Ok(bytes)
                }));
            } else if let Ok(bytes) = bytes {
                let offered: Vec<_> = bytes
                    .chunks_exact(4)
                    .map(|s| u32::from_ne_bytes([s[0], s[1], s[2], s[3]]))
                    .collect();
                self.target = choose(&offered, &self.private, &self.text);
                if self.target.is_some() {
                    relay.change(None, true);
                }
            }
        }

        fn put(
            &self,
            window: Window,
            property: Atom,
            target: Atom,
            format: u8,
            len: usize,
            data: *const c_void,
        ) {
            unsafe {
                (self.api.put)(
                    self.conn, 0, window, property, target, format, len as u32, data,
                );
            }
        }
        fn notify(&self, e: Event, success: bool) {
            let reply = [
                u32::from_ne_bytes([SELECTION_NOTIFY, 0, 0, 0]),
                e[1],
                e[3],
                e[4],
                e[5],
                if success { e[6] } else { 0 },
                0,
                0,
            ];
            unsafe {
                (self.api.send)(self.conn, 0, e[3], 0, reply.as_ptr().cast());
            }
        }
        fn request(&mut self, relay: &Relay, mut e: Event) {
            if e[6] == 0 {
                e[6] = e[5];
            }
            let result = (|| {
                let entry = relay.entry.as_ref().ok_or(Error::Gone)?;
                if e[2] != self.window
                    || e[4] != self.clip
                    || self.current_owner() != Some(self.window)
                    || self.outgoing.contains_key(&(e[3], e[6]))
                    || self
                        .renders
                        .iter()
                        .any(|(r, _)| r[3] == e[3] && r[6] == e[6])
                {
                    return Err(Error::Gone);
                }
                if e[5] == self.targets || e[5] == self.private[0] {
                    entry.apply(|| {
                        let targets = [
                            self.targets,
                            self.text[0],
                            self.text[1],
                            STRING,
                            self.private[0],
                        ];
                        if e[5] == self.targets {
                            self.put(e[3], e[6], ATOM, 32, targets.len(), targets.as_ptr().cast());
                        } else {
                            self.put(e[3], e[6], e[5], 8, 1, b"1".as_ptr().cast());
                        }
                        Ok(())
                    })?;
                    self.notify(e, true);
                } else if self.text.contains(&e[5])
                    && self.renders.len() + self.outgoing.len() < MAX_PENDING
                {
                    self.renders.push((e, relay.render()?));
                } else {
                    return Err(Error::Unsupported);
                }
                Ok(())
            })();
            if result.is_err() {
                self.notify(e, false);
            }
        }

        fn supply(
            &mut self,
            e: Event,
            entry: Arc<DelayedEntry>,
            bytes: Vec<u8>,
        ) -> Result<bool, Error> {
            let bytes = if e[5] == STRING {
                std::str::from_utf8(&bytes)
                    .map_err(|_| Error::Protocol)?
                    .chars()
                    .map(|c| u8::try_from(c).map_err(|_| Error::Unsupported))
                    .collect::<Result<Vec<_>, _>>()?
            } else {
                bytes
            };
            let incr = bytes.len() > CHUNK;
            entry.apply(|| {
                if self.current_owner() != Some(self.window) {
                    return Err(Error::Gone);
                }
                if incr {
                    unsafe {
                        (self.api.select)(
                            self.conn,
                            e[3],
                            1 << 11,
                            ptr::from_ref(&PROPERTY_CHANGE).cast(),
                        );
                    }
                    self.put(
                        e[3],
                        e[6],
                        self.incr,
                        32,
                        1,
                        ptr::from_ref(&(bytes.len() as u32)).cast(),
                    );
                } else {
                    self.put(e[3], e[6], e[5], 8, bytes.len(), bytes.as_ptr().cast());
                }
                self.notify(e, true);
                Ok(())
            })?;
            if incr {
                self.outgoing.insert(
                    (e[3], e[6]),
                    Outgoing {
                        entry,
                        bytes,
                        offset: 0,
                        target: e[5],
                        deadline: Instant::now() + OPERATION_TIMEOUT,
                    },
                );
            }
            Ok(incr)
        }

        fn chunk(&mut self, relay: &Relay, key: (Window, Atom)) {
            let Some(mut out) = self.outgoing.remove(&key) else {
                return;
            };
            let target = out.target;
            let entry = out.entry.clone();
            let result = entry.apply(|| {
                if Instant::now() >= out.deadline || self.current_owner() != Some(self.window) {
                    return Err(Error::Gone);
                }
                let chunk = out.next();
                self.put(key.0, key.1, target, 8, chunk.len(), chunk.as_ptr().cast());
                Ok(chunk.is_empty())
            });
            match result {
                Ok(false) => {
                    self.outgoing.insert(key, out);
                }
                other => {
                    self.unsubscribe(key.0);
                    (relay.rendered)(other.map(|_| ()));
                }
            }
        }

        fn unsubscribe(&self, window: Window) {
            if !self.outgoing.keys().any(|key| key.0 == window) {
                unsafe {
                    (self.api.select)(self.conn, window, 1 << 11, ptr::from_ref(&0u32).cast());
                }
            }
        }

        fn event(&mut self, relay: &mut Relay, e: Event) {
            let kind = e[0].to_ne_bytes()[0];
            match kind & 127 {
                k if k == self.fixes && kind == k && e[3] == self.clip => {
                    self.stamp = e[5];
                    self.owner = e[2];
                    self.target = None;
                    for (id, transfer) in self.incoming.drain() {
                        unsafe {
                            (self.api.destroy)(self.conn, id);
                        }
                        if let Some((_, reply)) = transfer.read {
                            let _ = reply.send(Err(Error::SnapshotChanged));
                        }
                    }
                    if self.owner != self.window {
                        relay.change(None, false);
                        if self.owner != 0 {
                            self.convert(self.targets, None);
                        }
                    }
                }
                SELECTION_REQUEST if kind == SELECTION_REQUEST => self.request(relay, e),
                SELECTION_NOTIFY
                    if e[3] == self.clip
                        && self
                            .incoming
                            .get(&e[2])
                            .is_some_and(|t| t.target == e[4] && t.body.is_none()) =>
                {
                    if let Some(t) = self.incoming.remove(&e[2]) {
                        self.finish(relay, e[2], t, e[5] == self.property);
                    }
                }
                PROPERTY_NOTIFY if kind == PROPERTY_NOTIFY => {
                    if e[4].to_ne_bytes()[0] == 1 {
                        self.chunk(relay, (e[1], e[2]));
                    } else if e[2] == self.property
                        && self.incoming.get(&e[1]).is_some_and(|t| t.body.is_some())
                        && let Some(t) = self.incoming.remove(&e[1])
                    {
                        self.finish(relay, e[1], t, true);
                    }
                }
                _ => {}
            }
        }
    }

    fn choose(offered: &[Atom], private: &[Atom], text: &[Atom]) -> Option<Atom> {
        if private.iter().any(|id| offered.contains(id)) {
            return None;
        }
        text.iter().copied().find(|id| offered.contains(id))
    }

    impl Desktop for X11 {
        fn name(&self) -> &'static str {
            "x11-xfixes"
        }
        fn interests(&self, wait: &mut Wait) {
            wait.add(unsafe { (self.api.fd)(self.conn) }, libc::POLLIN);
            for input in self.incoming.values() {
                wait.deadline(input.deadline);
            }
            for output in self.outgoing.values() {
                wait.deadline(output.deadline);
            }
            for (_, render) in &self.renders {
                wait.deadline(render.deadline);
            }
        }

        fn pump(&mut self, relay: &mut Relay) -> Result<bool, Error> {
            let mut more = true;
            for _ in 0..256 {
                let ptr = unsafe { (self.api.next)(self.conn) };
                if ptr.is_null() {
                    more = false;
                    break;
                }
                let e = unsafe { ptr.cast::<Event>().read() };
                unsafe {
                    libc::free(ptr.cast());
                }
                self.event(relay, e);
            }
            if unsafe { (self.api.error)(self.conn) } != 0 {
                return Err(Error::Stopped);
            }
            let now = Instant::now();
            let expired: Vec<_> = self
                .incoming
                .iter()
                .filter(|(_, t)| {
                    t.deadline <= now
                        || t.read
                            .as_ref()
                            .is_some_and(|(r, reply)| reply.is_closed() || relay.check(r).is_err())
                })
                .map(|(&w, _)| w)
                .collect();
            for w in expired {
                if let Some(t) = self.incoming.remove(&w) {
                    self.finish(relay, w, t, false);
                }
            }
            let stale: Vec<_> = self
                .outgoing
                .iter()
                .filter(|(_, t)| t.deadline <= now || t.entry.cancel.is_cancelled())
                .map(|(&key, _)| key)
                .collect();
            for key in stale {
                self.outgoing.remove(&key);
                self.unsubscribe(key.0);
                (relay.rendered)(Err(Error::Gone));
            }
            let rendering = self.renders.len();
            for (event, mut task) in std::mem::take(&mut self.renders) {
                match task.poll() {
                    None => self.renders.push((event, task)),
                    Some(bytes) => match bytes.and_then(|b| self.supply(event, task.entry, b)) {
                        Ok(true) => {}
                        Ok(false) => (relay.rendered)(Ok(())),
                        Err(e) => {
                            self.notify(event, false);
                            (relay.rendered)(Err(e));
                        }
                    },
                }
            }
            unsafe {
                (self.api.flush)(self.conn);
            }
            // supply() can queue XCB events during its owner round trip.
            Ok(more || self.renders.len() != rendering)
        }

        fn read(&mut self, _: &Relay, request: SourceRead, reply: Reply<Vec<u8>>) {
            if let Some(target) = self.target
                && self.incoming.len() < MAX_PENDING
                && self.current_owner() == Some(self.owner)
            {
                self.convert(target, Some((request, reply)));
            } else {
                let _ = reply.send(Err(Error::Read));
            }
        }
        fn install(&mut self, relay: &mut Relay, entry: Arc<DelayedEntry>) -> Result<(), Error> {
            entry.apply(|| {
                self.replace_owner(self.owner, self.window)
                    .then_some(())
                    .ok_or(Error::SnapshotChanged)
            })?;
            self.owner = self.window;
            self.target = None;
            relay.change(Some(entry), true);
            Ok(())
        }
        fn release(&mut self) {
            self.replace_owner(self.window, 0);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        // Only run against a disposable display; never replace the user's clipboard.
        #[tokio::test]
        #[ignore = "run with xvfb-run -a"]
        async fn xvfb_delayed_selection_round_trip() {
            let (requests, mut queue) = mpsc::channel(4);
            let (owner, _) =
                RelayHost::start_on(SessionKind::X11, requests, Arc::new(|_| {})).unwrap();
            let mut reader = X11::open().unwrap();
            let (changes, _) = watch::channel(Snapshot {
                revision: HostRevision(0),
                formats: vec![],
                owned: false,
            });
            let (requests, _) = mpsc::channel(1);
            let mut relay = Relay {
                waker: Waker::noop().clone(),
                changes,
                requests,
                rendered: Arc::new(|_| {}),
                entry: None,
            };
            // An ordinary paste consumer, not a second relay filtering our origin.
            reader.private.clear();
            owner
                .install_delayed(
                    super::super::tests::entry(),
                    owner.observed().revision,
                    vec![TEXT],
                )
                .await
                .unwrap();
            let deadline = Instant::now() + OPERATION_TIMEOUT;
            while reader.target.is_none() {
                assert!(Instant::now() < deadline);
                reader.pump(&mut relay).unwrap();
                tokio::time::sleep(TICK).await;
            }
            assert!(queue.try_recv().is_err());
            let (tx, mut rx) = oneshot::channel();
            reader.read(
                &relay,
                SourceRead {
                    revision: relay.changes.borrow().revision,
                    format: TEXT,
                    permit: Arc::new(crate::system_clipboard::PeerPermit::companion_local()),
                    cancel: tokio_util::sync::CancellationToken::new(),
                },
                tx,
            );
            let body = "剪贴板".repeat(CHUNK / 4).into_bytes();
            loop {
                assert!(Instant::now() < deadline);
                reader.pump(&mut relay).unwrap();
                if let Ok(RenderRequest::Format { reply, .. }) = queue.try_recv() {
                    reply.send(Ok(body.clone())).unwrap();
                }
                if let Ok(result) = rx.try_recv() {
                    assert_eq!(result.unwrap(), body);
                    break;
                }
                tokio::time::sleep(TICK).await;
            }
            owner.close().await;
        }

        #[test]
        fn private_targets_override_text_and_incr_ends_with_zero_length() {
            assert_eq!(choose(&[31, 8], &[7], &[8, 31]), Some(8));
            assert_eq!(choose(&[31, 7, 8], &[7], &[8, 31]), None);
            let mut out = Outgoing {
                entry: super::super::tests::entry(),
                target: 31,
                bytes: vec![0; CHUNK + 3],
                offset: 0,
                deadline: Instant::now() + OPERATION_TIMEOUT,
            };
            assert_eq!(out.next().len(), CHUNK);
            assert_eq!(out.next().len(), 3);
            assert!(out.next().is_empty());
        }
    }
}

mod wayland {
    //! The v1 subset shared by ext-data-control and wlr-data-control.
    //! Dedicated connection, one seat. wl-paste --watch cannot delay reads or
    //! preserve private MIME markers, so never use it as a relay fallback.
    use super::*;
    use std::{
        collections::VecDeque,
        fs::File,
        io::{self, Read, Write},
        os::{
            fd::{AsRawFd, FromRawFd, OwnedFd},
            unix::net::UnixStream,
        },
    };
    const DISPLAY: u32 = 1;
    const REGISTRY: u32 = 2;
    const MANAGER: u32 = 4;
    const SEAT: u32 = 5;
    const DEVICE: u32 = 6;
    const EXT: &str = "ext_data_control_manager_v1";
    const WLR: &str = "zwlr_data_control_manager_v1";
    const TYPES: [&str; 3] = [MIME, "text/plain", "UTF8_STRING"];

    fn word(bytes: &[u8]) -> Result<u32, Error> {
        Ok(u32::from_ne_bytes(
            bytes
                .get(..4)
                .ok_or(Error::Protocol)?
                .try_into()
                .map_err(|_| Error::Protocol)?,
        ))
    }
    fn string(bytes: &[u8]) -> Result<&str, Error> {
        let n = word(bytes)? as usize;
        let s = bytes
            .get(4..4 + n)
            .and_then(|b| CStr::from_bytes_with_nul(b).ok())
            .ok_or(Error::Protocol)?;
        s.to_str().map_err(|_| Error::Protocol)
    }
    fn encode(name: &str) -> Vec<u8> {
        let mut bytes = ((name.len() + 1) as u32).to_ne_bytes().to_vec();
        bytes.extend(name.as_bytes());
        bytes.resize((bytes.len() + 1).next_multiple_of(4), 0);
        bytes
    }

    struct Wire {
        socket: UnixStream,
        bytes: Vec<u8>,
        fds: VecDeque<OwnedFd>,
    }
    type Message = (u32, u16, Vec<u8>);

    impl Wire {
        fn packet(id: u32, op: u16, args: &[u8]) -> Vec<u8> {
            let mut packet = id.to_ne_bytes().to_vec();
            packet.extend(op.to_ne_bytes());
            packet.extend(((8 + args.len()) as u16).to_ne_bytes());
            packet.extend(args);
            packet
        }

        fn send(
            &mut self,
            id: u32,
            op: u16,
            args: &[u8],
            fd: Option<OwnedFd>,
        ) -> Result<(), Error> {
            let mut packet = Self::packet(id, op, args);
            if let Some(fd) = fd {
                // Align cmsghdr and transfer exactly one owned pipe end.
                unsafe {
                    let mut msg: libc::msghdr = std::mem::zeroed();
                    let mut control = [0usize; 8];
                    let mut iov = libc::iovec {
                        iov_base: packet.as_mut_ptr().cast(),
                        iov_len: packet.len(),
                    };
                    msg.msg_iov = &mut iov;
                    msg.msg_iovlen = 1;
                    msg.msg_control = control.as_mut_ptr().cast();
                    msg.msg_controllen = libc::CMSG_SPACE(4) as _;
                    let hdr = libc::CMSG_FIRSTHDR(&msg);
                    (*hdr).cmsg_level = libc::SOL_SOCKET;
                    (*hdr).cmsg_type = libc::SCM_RIGHTS;
                    (*hdr).cmsg_len = libc::CMSG_LEN(4) as _;
                    libc::CMSG_DATA(hdr)
                        .cast::<c_int>()
                        .write_unaligned(fd.as_raw_fd());
                    if libc::sendmsg(self.socket.as_raw_fd(), &msg, libc::MSG_NOSIGNAL)
                        != packet.len() as isize
                    {
                        return Err(Error::Write);
                    }
                }
            } else {
                self.socket.write_all(&packet).map_err(|_| Error::Write)?;
            }
            Ok(())
        }
        fn request(&mut self, id: u32, op: u16, arg: u32) -> Result<(), Error> {
            self.send(id, op, &arg.to_ne_bytes(), None)
        }
        fn next(&mut self) -> Result<Option<Message>, Error> {
            loop {
                if self.bytes.len() >= 8 {
                    let size = u16::from_ne_bytes([self.bytes[6], self.bytes[7]]) as usize;
                    if size < 8 || size % 4 != 0 {
                        return Err(Error::Protocol);
                    }
                    if self.bytes.len() >= size {
                        let id = word(&self.bytes)?;
                        let op = u16::from_ne_bytes([self.bytes[4], self.bytes[5]]);
                        if id == DISPLAY && op == 0 {
                            return Err(Error::Unavailable);
                        }
                        let args = self.bytes[8..size].to_vec();
                        self.bytes.drain(..size);
                        return Ok(Some((id, op, args)));
                    }
                }
                let mut data = [0u8; 8192];
                unsafe {
                    let mut control = [0usize; 64];
                    let mut msg: libc::msghdr = std::mem::zeroed();
                    let mut iov = libc::iovec {
                        iov_base: data.as_mut_ptr().cast(),
                        iov_len: data.len(),
                    };
                    msg.msg_iov = &mut iov;
                    msg.msg_iovlen = 1;
                    msg.msg_control = control.as_mut_ptr().cast();
                    msg.msg_controllen = std::mem::size_of_val(&control) as _;
                    let n = libc::recvmsg(
                        self.socket.as_raw_fd(),
                        &mut msg,
                        libc::MSG_CMSG_CLOEXEC | libc::MSG_DONTWAIT,
                    );
                    if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock {
                        return Ok(None);
                    }
                    if n <= 0 {
                        return Err(Error::Stopped);
                    }
                    let mut hdr = libc::CMSG_FIRSTHDR(&msg);
                    while !hdr.is_null() {
                        if (*hdr).cmsg_level == libc::SOL_SOCKET
                            && (*hdr).cmsg_type == libc::SCM_RIGHTS
                        {
                            let count = ((*hdr).cmsg_len as usize - libc::CMSG_LEN(0) as usize) / 4;
                            for i in 0..count {
                                let fd =
                                    libc::CMSG_DATA(hdr).cast::<c_int>().add(i).read_unaligned();
                                self.fds.push_back(OwnedFd::from_raw_fd(fd));
                            }
                        }
                        hdr = libc::CMSG_NXTHDR(&msg, hdr);
                    }
                    if msg.msg_flags & libc::MSG_CTRUNC != 0 || self.fds.len() > 64 {
                        return Err(Error::Protocol);
                    }
                    self.bytes.extend(&data[..n as usize]);
                }
            }
        }

        fn wait(&mut self, deadline: Instant) -> Result<Message, Error> {
            while Instant::now() < deadline {
                if let Some(event) = self.next()? {
                    return Ok(event);
                }
                let mut wait = Wait::default();
                wait.add(self.socket.as_raw_fd(), libc::POLLIN);
                wait.deadline(deadline);
                wait.block()?;
            }
            Err(Error::Unavailable)
        }

        fn bind(&mut self, global: u32, interface: &str, id: u32) -> Result<(), Error> {
            let mut args = global.to_ne_bytes().to_vec();
            args.extend(encode(interface));
            args.extend(1u32.to_ne_bytes());
            args.extend(id.to_ne_bytes());
            self.send(REGISTRY, 0, &args, None)
        }
    }

    fn nonblocking(file: &File) -> Result<(), Error> {
        let fd = file.as_raw_fd();
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
                return Err(Error::Unavailable);
            }
        }
        Ok(())
    }

    struct Receive {
        file: File,
        request: SourceRead,
        reply: Reply<Vec<u8>>,
        bytes: Vec<u8>,
        deadline: Instant,
    }
    impl Receive {
        fn step(&mut self, relay: &Relay) -> Result<bool, Error> {
            relay.check(&self.request)?;
            if self.reply.is_closed() || Instant::now() >= self.deadline {
                return Err(Error::Gone);
            }
            let mut buf = [0; 16384];
            loop {
                match self.file.read(&mut buf) {
                    Ok(0) => {
                        TEXT.validate_body(&self.bytes)?;
                        return Ok(true);
                    }
                    Ok(n) if self.bytes.len() + n <= MAX_TEXT_BYTES => self.bytes.extend(&buf[..n]),
                    Ok(_) => return Err(Error::TooLarge),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                    Err(_) => return Err(Error::Read),
                }
            }
        }
    }

    struct SendText {
        file: File,
        render: Render,
        body: Option<Vec<u8>>,
        offset: usize,
    }
    impl SendText {
        fn step(&mut self) -> Result<bool, Error> {
            if Instant::now() >= self.render.deadline {
                return Err(Error::Gone);
            }
            if self.body.is_none() {
                self.body = self.render.poll().transpose()?;
            }
            let Some(bytes) = &self.body else {
                return Ok(false);
            };
            self.render
                .entry
                .apply(|| match self.file.write(&bytes[self.offset..]) {
                    Ok(0) if self.offset < bytes.len() => Err(Error::Write),
                    Ok(n) => {
                        self.offset += n;
                        Ok(self.offset == bytes.len())
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(false),
                    Err(_) => Err(Error::Write),
                })
        }
    }

    #[derive(Default)]
    struct Offer {
        private: bool,
        own: bool,
        text: Option<&'static str>,
    }
    impl Offer {
        fn add(&mut self, name: &str, marker: &str) {
            self.private |=
                PRIVATE.iter().any(|m| name.eq_ignore_ascii_case(m)) || name.starts_with(ORIGIN);
            self.own |= name == marker && !marker.is_empty();
            if self.text.is_none() || name == MIME {
                self.text = TYPES.iter().copied().find(|t| *t == name);
            }
        }
    }

    pub(super) struct Wayland {
        wire: Wire,
        backend: &'static str,
        globals: [u32; 2],
        offers: HashMap<u32, Offer>,
        selection: u32,
        caught_up: bool,
        source: u32,
        marker: String,
        next_id: u32,
        reads: Vec<Receive>,
        writes: Vec<SendText>,
    }

    impl Wayland {
        pub(super) fn open() -> Result<Self, &'static str> {
            let display = PathBuf::from(
                std::env::var_os("WAYLAND_DISPLAY").unwrap_or_else(|| "wayland-0".into()),
            );
            let path = if display.is_absolute() {
                display
            } else {
                std::env::var_os("XDG_RUNTIME_DIR")
                    .map(PathBuf::from)
                    .filter(|p| p.is_absolute())
                    .ok_or("wayland_runtime_dir_missing")?
                    .join(display)
            };
            let socket = UnixStream::connect(path).map_err(|_| "wayland_display_unreachable")?;
            socket
                .set_write_timeout(Some(Duration::from_millis(250)))
                .map_err(|_| "wayland_timeout_setup_failed")?;
            let mut wire = Wire {
                socket,
                bytes: vec![],
                fds: VecDeque::new(),
            };
            let deadline = Instant::now() + Duration::from_secs(1);
            let mut globals = HashMap::new();
            let registry = || "wayland_registry_unavailable";
            wire.request(DISPLAY, 1, REGISTRY)
                .and_then(|_| wire.request(DISPLAY, 0, 3))
                .map_err(|_| registry())?;
            loop {
                let (id, op, args) = wire.wait(deadline).map_err(|_| registry())?;
                if id == 3 {
                    break;
                }
                if id == REGISTRY && op == 0 {
                    let global = word(&args).map_err(|_| registry())?;
                    let interface = string(&args[4..]).map_err(|_| registry())?;
                    if matches!(interface, EXT | WLR | "wl_seat") {
                        globals.entry(interface.to_owned()).or_insert(global);
                    }
                }
            }
            let backend = if globals.contains_key(EXT) { EXT } else { WLR };
            let manager = *globals.get(backend).ok_or("wayland_data_control_missing")?;
            let seat = *globals.get("wl_seat").ok_or("wayland_seat_missing")?;
            wire.bind(manager, backend, MANAGER)
                .and_then(|_| wire.bind(seat, "wl_seat", SEAT))
                .and_then(|_| {
                    wire.send(
                        MANAGER,
                        1,
                        &[DEVICE.to_ne_bytes(), SEAT.to_ne_bytes()].concat(),
                        None,
                    )
                })
                .and_then(|_| wire.request(DISPLAY, 0, 7))
                .map_err(|_| "wayland_data_control_bind_failed")?;
            let mut desktop = Self {
                wire,
                backend,
                globals: [manager, seat],
                offers: HashMap::new(),
                selection: 0,
                caught_up: false,
                source: 0,
                marker: String::new(),
                next_id: 8,
                reads: vec![],
                writes: vec![],
            };
            // Consume the initial selection without advertising pre-session data.
            loop {
                let event = desktop
                    .wire
                    .wait(deadline)
                    .map_err(|_| "wayland_data_control_denied")?;
                if event.0 == 7 {
                    break;
                }
                desktop
                    .event(event, None)
                    .map_err(|_| "wayland_data_control_inactive")?;
            }
            Ok(desktop)
        }

        fn discard(&mut self, id: u32) -> Result<(), Error> {
            if self.offers.remove(&id).is_some() {
                self.wire.send(id, 1, &[], None)?;
            }
            Ok(())
        }

        fn event(
            &mut self,
            (id, op, args): Message,
            relay: Option<&mut Relay>,
        ) -> Result<(), Error> {
            match (id, op) {
                (REGISTRY, 1) if self.globals.contains(&word(&args)?) => {
                    return Err(Error::Stopped);
                }
                (DEVICE, 0) => {
                    self.offers.insert(word(&args)?, Offer::default());
                }
                (DEVICE, 1) => {
                    let selection = word(&args)?;
                    if self.selection != selection {
                        self.discard(self.selection)?;
                    }
                    self.selection = selection;
                    let offer = self.offers.get(&selection);
                    if !offer.is_some_and(|o| o.own)
                        && let Some(relay) = relay
                    {
                        relay.change(None, offer.is_some_and(|o| !o.private && o.text.is_some()));
                    }
                }
                (DEVICE, 2) => return Err(Error::Stopped),
                (DEVICE, 3) => self.discard(word(&args)?)?,
                (_, 0) if self.offers.contains_key(&id) => {
                    if let Some(offer) = self.offers.get_mut(&id) {
                        offer.add(string(&args)?, &self.marker);
                    }
                }
                (_, 0) if id >= 8 && id < 0xff000000 => {
                    let file = File::from(self.wire.fds.pop_front().ok_or(Error::Protocol)?);
                    let name = string(&args)?;
                    if self.source == id
                        && let Some(relay) = relay
                    {
                        if name == self.marker {
                            return Ok(());
                        }
                        if TYPES.contains(&name)
                            && self.writes.len() < MAX_PENDING
                            && let Ok(render) = relay.render()
                        {
                            nonblocking(&file)?;
                            self.writes.push(SendText {
                                file,
                                render,
                                body: None,
                                offset: 0,
                            });
                        }
                    }
                }
                (_, 1) if id == self.source && id != 0 => {
                    self.release();
                    if let Some(relay) = relay
                        && relay.entry.is_some()
                    {
                        relay.change(None, false);
                    }
                }
                _ => {}
            }
            Ok(())
        }

        fn receive(&mut self) -> Result<File, Error> {
            let offer = self
                .offers
                .get(&self.selection)
                .filter(|o| !o.private)
                .ok_or(Error::Gone)?;
            let mime = offer.text.ok_or(Error::Unsupported)?;
            let mut fds = [-1; 2];
            if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
                return Err(Error::Read);
            }
            let read = unsafe { File::from_raw_fd(fds[0]) };
            let write = unsafe { OwnedFd::from_raw_fd(fds[1]) };
            nonblocking(&read)?;
            self.wire
                .send(self.selection, 0, &encode(mime), Some(write))?;
            Ok(read)
        }
    }

    impl Desktop for Wayland {
        fn name(&self) -> &'static str {
            self.backend
        }
        fn release(&mut self) {
            // Destroy the specific source, never set_selection(NULL): a newer
            // selection may already belong to another application.
            if self.source != 0 {
                let _ = self.wire.send(self.source, 1, &[], None);
                self.source = 0;
                self.marker.clear();
            }
        }
        fn install(&mut self, relay: &mut Relay, entry: Arc<DelayedEntry>) -> Result<(), Error> {
            // An exhausted pump has not observed the end of the event queue.
            // Yield this attempt, not the command loop, to the next batch.
            if !self.caught_up {
                return Err(Error::Busy);
            }
            let id = self.next_id;
            let result = entry.apply(|| {
                self.release();
                self.next_id += 1;
                self.marker = format!("{ORIGIN};id={id}-{}", entry.key.version.instance);
                self.wire.request(MANAGER, 0, id)?;
                self.source = id;
                for name in TYPES.into_iter().chain([self.marker.as_str()]) {
                    self.wire.send(id, 0, &encode(name), None)?;
                }
                self.wire.request(DEVICE, 0, id)
            });
            if let Err(e) = result {
                if self.source == id {
                    self.release();
                }
                return Err(e);
            }
            relay.change(Some(entry), true);
            Ok(())
        }
        fn read(&mut self, _: &Relay, request: SourceRead, reply: Reply<Vec<u8>>) {
            if self.reads.len() >= MAX_PENDING {
                let _ = reply.send(Err(Error::Busy));
                return;
            }
            match self.receive() {
                Ok(file) => self.reads.push(Receive {
                    file,
                    request,
                    reply,
                    bytes: vec![],
                    deadline: Instant::now() + OPERATION_TIMEOUT,
                }),
                Err(e) => {
                    let _ = reply.send(Err(e));
                }
            }
        }
        fn interests(&self, wait: &mut Wait) {
            wait.add(self.wire.socket.as_raw_fd(), libc::POLLIN);
            for read in &self.reads {
                wait.add(read.file.as_raw_fd(), libc::POLLIN);
                wait.deadline(read.deadline);
            }
            for write in &self.writes {
                if write.body.is_some() {
                    wait.add(write.file.as_raw_fd(), libc::POLLOUT);
                }
                wait.deadline(write.render.deadline);
            }
        }

        fn pump(&mut self, relay: &mut Relay) -> Result<bool, Error> {
            let mut more = true;
            self.caught_up = false;
            for _ in 0..256 {
                let Some(event) = self.wire.next()? else {
                    more = false;
                    self.caught_up = self.wire.bytes.is_empty();
                    break;
                };
                self.event(event, Some(relay))?;
            }
            for mut read in std::mem::take(&mut self.reads) {
                match read.step(relay) {
                    Ok(false) => self.reads.push(read),
                    result => {
                        let _ = read.reply.send(result.map(|_| read.bytes));
                    }
                }
            }
            for mut write in std::mem::take(&mut self.writes) {
                match write.step() {
                    Ok(false) => self.writes.push(write),
                    result => (relay.rendered)(result.map(|_| ())),
                }
            }
            // A partial message needs another socket wakeup, not a spin.
            Ok(more)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn install_cannot_overtake_a_queued_selection() {
            for changed in [true, false] {
                let (client, server) = UnixStream::pair().unwrap();
                let wire = |socket| Wire {
                    socket,
                    bytes: vec![],
                    fds: VecDeque::new(),
                };
                let mut compositor = wire(server);
                let mut desktop = Wayland {
                    wire: wire(client),
                    backend: EXT,
                    globals: [1, 2],
                    offers: HashMap::new(),
                    selection: 0,
                    caught_up: false,
                    source: 0,
                    marker: String::new(),
                    next_id: 8,
                    reads: vec![],
                    writes: vec![],
                };
                let revision = HostRevision(1);
                let mut relay = Relay {
                    waker: Waker::noop().clone(),
                    changes: watch::channel(Snapshot {
                        revision,
                        formats: vec![],
                        owned: false,
                    })
                    .0,
                    requests: mpsc::channel(1).0,
                    rendered: Arc::new(|_| panic!()),
                    entry: None,
                };
                let id = 0xff000001;
                compositor.request(DEVICE, 0, id).unwrap();
                let formats = Wire::packet(id, 0, &encode(MIME)).repeat(255);
                compositor.socket.write_all(&formats).unwrap();
                if changed {
                    compositor.request(DEVICE, 1, id).unwrap();
                }
                let entry = super::super::tests::entry();
                assert!(desktop.pump(&mut relay).unwrap());
                assert_eq!(
                    desktop.install_if_current(&mut relay, entry.clone(), revision),
                    Err(Error::Busy)
                );
                assert!(compositor.next().unwrap().is_none());
                assert!(!desktop.pump(&mut relay).unwrap());
                if changed {
                    assert_eq!(
                        desktop.install_if_current(&mut relay, entry, revision),
                        Err(Error::SnapshotChanged)
                    );
                    assert_eq!(desktop.selection, id);
                    assert!(compositor.next().unwrap().is_none());
                } else {
                    desktop
                        .install_if_current(&mut relay, entry, revision)
                        .unwrap();
                    assert!(relay.changes.borrow().owned);
                    let source = desktop.source;
                    let cancelled = super::super::tests::entry();
                    cancelled.retire();
                    let revision = relay.changes.borrow().revision;
                    assert_eq!(
                        desktop.install_if_current(&mut relay, cancelled, revision),
                        Err(Error::Gone)
                    );
                    assert_eq!(desktop.source, source);
                }
            }
        }

        #[test]
        fn reject_private_even_after_text() {
            let mut offer = Offer::default();
            offer.add(MIME, "");
            assert!(offer.text.is_some());
            offer.add("MioCubeLocalOnlySecret", "");
            assert!(offer.private);
            assert_eq!(string(&encode(MIME)), Ok(MIME));
            assert!(string(&[255; 8]).is_err());
        }

        #[test]
        fn receive_and_send_use_a_separate_owned_descriptor() {
            let (a, b) = UnixStream::pair().unwrap();
            let wire = |socket| Wire {
                socket,
                bytes: vec![],
                fds: VecDeque::new(),
            };
            let (mut client, mut compositor) = (wire(a), wire(b));
            let (mut reader, writer) = UnixStream::pair().unwrap();
            compositor
                .send(8, 0, &encode(MIME), Some(writer.into()))
                .unwrap();
            let (id, op, args) = client.wait(Instant::now() + OPERATION_TIMEOUT).unwrap();
            assert_eq!((id, op), (8, 0));
            assert_eq!(string(&args), Ok(MIME));
            let mut output = File::from(client.fds.pop_front().unwrap());
            output.write_all(b"paste").unwrap();
            drop(output);
            let mut bytes = Vec::new();
            reader.read_to_end(&mut bytes).unwrap();
            assert_eq!(bytes, b"paste");
            assert!(client.fds.is_empty());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        clipboard::{EntryRef, EntryVersion},
        system_clipboard::PeerPermit,
    };

    pub(super) fn entry() -> Arc<DelayedEntry> {
        let permit = Arc::new(PeerPermit::companion_local());
        Arc::new(DelayedEntry::new(
            EntryRef {
                source: permit.peer,
                version: EntryVersion {
                    instance: 1,
                    generation: 1,
                },
            },
            Instant::now() + OPERATION_TIMEOUT,
            permit,
        ))
    }

    #[test]
    fn render_completion_wakes_a_parked_desktop() {
        let (mut events, signal) = UnixStream::pair().unwrap();
        events.set_nonblocking(true).unwrap();
        let (tx, result) = oneshot::channel();
        let mut render = Render {
            entry: entry(),
            deadline: Instant::now() + OPERATION_TIMEOUT,
            result,
            waker: Waker::from(Arc::new(Signal(signal))),
        };
        assert_eq!(render.poll(), None);
        tx.send(Ok(b"ready".to_vec())).unwrap();
        assert_eq!(events.read(&mut [0]).unwrap(), 1);
        assert_eq!(render.poll(), Some(Ok(b"ready".to_vec())));
    }

    #[test]
    fn headless_has_no_fake_host() {
        assert_eq!(open(SessionKind::Headless).err(), Some("linux_no_display"));
    }

    #[test]
    fn replacement_and_revocation_reject_late_render_and_same_text_revisions_differ() {
        let (changes, rx) = watch::channel(Snapshot {
            revision: HostRevision(0),
            formats: vec![],
            owned: false,
        });
        let (requests, mut queue) = mpsc::channel(1);
        let mut relay = Relay {
            waker: Waker::noop().clone(),
            changes,
            requests,
            rendered: Arc::new(|_| {}),
            entry: None,
        };
        let delayed = entry();
        relay.change(Some(delayed.clone()), true);
        assert!(queue.try_recv().is_err());
        let mut task = relay.render().unwrap();
        let RenderRequest::Format { reply, .. } = queue.try_recv().unwrap() else {
            panic!()
        };
        delayed.retire();
        reply.send(Ok(b"late".to_vec())).unwrap();
        assert_eq!(task.poll(), Some(Err(Error::Gone)));
        relay.change(None, true);
        let first = rx.borrow().revision;
        relay.change(None, true);
        assert_ne!(rx.borrow().revision, first);
        assert!(!rx.borrow().owned);
        assert!(relay.render().is_err());
    }
}

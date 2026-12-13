use std::{
    io,
    sync::{Arc, Mutex, mpsc as std_mpsc},
    thread::{self, JoinHandle},
    time::Instant,
};

use miocube_windows_media::{
    desktop_switch::{DesktopSwitchPolicy, InputDesktopBinder},
    is_desktop_switch_error,
};

use crate::{
    desktop_input::{Input, PhysicalKey, Point, Rect},
    windows_desktop_input::{inject_desktop_point, inject_event, interactive_for_policy},
};

use super::{
    ViewerEvent,
    display_routing::DesktopRect,
    viewer_input::HeldControls,
    windows_stream_injector::{self, StreamInjector},
};

pub(super) const STREAM_INPUT_MARKER: usize = 0x4d49_4f53;
const INPUT_WORKER_QUEUE_DEPTH: usize = 256;

/// Capture owns the switch generation. A delayed IDR callback cannot activate
/// a rectangle once another capture has started replacing it.
#[derive(Clone, Default)]
pub struct ActiveMonitor(Arc<Mutex<TargetLease>>);

#[derive(Default)]
struct TargetLease {
    generation: u64,
    active: Option<DesktopRect>,
}

impl ActiveMonitor {
    pub fn new(origin: (i32, i32), width: u32, height: u32) -> io::Result<Self> {
        let monitor = Self::default();
        monitor.initialize(origin, width, height)?;
        Ok(monitor)
    }

    pub(super) fn initialize(&self, origin: (i32, i32), width: u32, height: u32) -> io::Result<()> {
        let rect = DesktopRect::new(origin.0, origin.1, width, height);
        if rect.edges().is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid captured monitor bounds",
            ));
        }
        let mut lease = self.0.lock().unwrap();
        assert_eq!(lease.generation, 0);
        lease.generation = 1;
        lease.active = Some(rect);
        Ok(())
    }

    pub(super) fn begin_switch(&self) -> u64 {
        let mut lease = self.0.lock().unwrap();
        lease.active = None;
        lease.generation += 1;
        lease.generation
    }

    pub(super) fn commit(&self, generation: u64, rect: DesktopRect) {
        let mut lease = self.0.lock().unwrap();
        if lease.generation == generation && lease.active.is_none() {
            lease.active = Some(rect);
        }
    }

    pub(crate) fn get(&self) -> Option<DesktopRect> {
        self.0.lock().unwrap().active
    }

    pub(crate) fn press_generation(&self) -> Option<u64> {
        let lease = self.0.lock().unwrap();
        lease.active.map(|_| lease.generation)
    }

    /// The journal is committed outside this lock. Never inject a press
    /// into a different display, even if its rectangle happens to match.
    pub(crate) fn dispatch_press(
        &self,
        generation: u64,
        inject: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let lease = self.0.lock().unwrap();
        if lease.generation != generation || lease.active.is_none() {
            return Err(io::Error::other("stream display changed before press"));
        }
        inject()
    }

    /// Keep target validation and dispatch on the same side of begin_switch.
    pub(crate) fn dispatch(
        &self,
        event: ViewerEvent,
        apply: impl FnOnce(ViewerEvent, Option<DesktopRect>) -> io::Result<()>,
    ) -> io::Result<()> {
        let lease = self.0.lock().unwrap();
        match (&event, lease.active) {
            (
                ViewerEvent::ReleaseInput
                | ViewerEvent::Key { down: false, .. }
                | ViewerEvent::Button { down: false, .. },
                _,
            )
            | (_, Some(_)) => apply(event, lease.active),
            (ViewerEvent::TouchFrame(_), None) => apply(ViewerEvent::ReleaseInput, None),
            _ => Ok(()),
        }
    }
}

enum StreamInputCmd {
    Apply(ViewerEvent, std_mpsc::SyncSender<io::Result<()>>),
    Release(std_mpsc::SyncSender<io::Result<()>>),
    Stop,
}

/// Input owned by one authorized stream on the captured Windows monitor.
///
/// Runs all Win32 `SetThreadDesktop` / `SendInput` / `EnumDisplayMonitors`
/// calls on a dedicated windowless, hookless OS thread (`miocube-stream-input`)
/// so Tokio worker threads never have their thread desktop mutated and secure
/// desktops (`Winlogon`, UAC) receive input cleanly in service-agent mode.
pub struct WindowsInputSession {
    tx: Option<std_mpsc::SyncSender<StreamInputCmd>>,
    handle: Option<JoinHandle<()>>,
}

impl WindowsInputSession {
    pub fn new(origin: (i32, i32), width: u32, height: u32) -> io::Result<Self> {
        Self::new_with_policy(origin, width, height, DesktopSwitchPolicy::standalone())
    }

    pub fn new_with_policy(
        origin: (i32, i32),
        width: u32,
        height: u32,
        policy: DesktopSwitchPolicy,
    ) -> io::Result<Self> {
        Ok(Self::with_monitor_and_policy(
            ActiveMonitor::new(origin, width, height)?,
            policy,
        ))
    }

    /// Input session whose target display follows `monitor` (live display switching).
    pub fn with_monitor(monitor: ActiveMonitor) -> Self {
        Self::with_monitor_and_policy(monitor, DesktopSwitchPolicy::standalone())
    }

    /// Input session bound to `monitor` under the given desktop-switching `policy`.
    pub fn with_monitor_and_policy(monitor: ActiveMonitor, policy: DesktopSwitchPolicy) -> Self {
        let (tx, rx) = std_mpsc::sync_channel::<StreamInputCmd>(INPUT_WORKER_QUEUE_DEPTH);
        let handle = thread::Builder::new()
            .name("miocube-stream-input".to_owned())
            .spawn(move || run_stream_input_worker(monitor, policy, rx))
            .ok();
        Self {
            tx: handle.is_some().then_some(tx),
            handle,
        }
    }

    pub fn apply(&mut self, event: ViewerEvent) -> io::Result<()> {
        if matches!(
            event,
            ViewerEvent::Presented { .. }
                | ViewerEvent::RequestKeyframe { .. }
                | ViewerEvent::SendCtrlAltDel
                | ViewerEvent::KeepAlive
        ) {
            return Ok(());
        }
        let Some(tx) = self.tx.as_ref() else {
            return Err(io::Error::other(
                "Windows stream input worker thread is unavailable",
            ));
        };
        let (ack_tx, ack_rx) = std_mpsc::sync_channel(1);
        tx.send(StreamInputCmd::Apply(event, ack_tx))
            .map_err(|_| io::Error::other("Windows stream input worker stopped"))?;
        ack_rx
            .recv()
            .map_err(|_| io::Error::other("Windows stream input worker exited"))?
    }

    pub fn release(&mut self) -> io::Result<()> {
        let Some(tx) = self.tx.as_ref() else {
            return Ok(());
        };
        let (ack_tx, ack_rx) = std_mpsc::sync_channel(1);
        if tx.send(StreamInputCmd::Release(ack_tx)).is_err() {
            return Ok(());
        }
        ack_rx
            .recv()
            .map_err(|_| io::Error::other("Windows stream input worker exited"))?
    }
}

impl Drop for WindowsInputSession {
    fn drop(&mut self) {
        if let Err(error) = self.release() {
            eprintln!("could not release Windows streaming input: {error}");
        }
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(StreamInputCmd::Stop);
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn is_transient_desktop_error(policy: DesktopSwitchPolicy, err: &io::Error) -> bool {
    policy.allow_secure_desktops
        && (is_desktop_switch_error(err)
            || matches!(
                err.kind(),
                io::ErrorKind::WouldBlock
                    | io::ErrorKind::PermissionDenied
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::Interrupted
                    | io::ErrorKind::NotFound
            ))
}

struct WorkerState {
    monitor: ActiveMonitor,
    policy: DesktopSwitchPolicy,
    binder: InputDesktopBinder,
    held: HeldControls,
    injector: StreamInjector,
    pending_releases: Vec<ViewerEvent>,
    last_sync: Option<Instant>,
}

impl WorkerState {
    fn new(monitor: ActiveMonitor, policy: DesktopSwitchPolicy) -> Self {
        Self {
            monitor,
            policy,
            binder: InputDesktopBinder::new(policy),
            held: HeldControls::default(),
            injector: StreamInjector::default(),
            pending_releases: Vec::new(),
            last_sync: None,
        }
    }

    fn sync_if_due(&mut self) {
        if !self.policy.allow_secure_desktops {
            return;
        }
        let due = self
            .last_sync
            .is_none_or(|prev| prev.elapsed() >= self.policy.poll_interval);
        if due {
            let _ = self.binder.sync();
            self.last_sync = Some(Instant::now());
        }
    }

    fn run_with_rebind<F>(&mut self, mut op: F) -> io::Result<()>
    where
        F: FnMut() -> io::Result<()>,
    {
        match op() {
            Ok(()) => Ok(()),
            Err(err) if self.policy.allow_secure_desktops => {
                let _ = self.binder.force_rebind();
                self.last_sync = Some(Instant::now());
                op().or(Err(err))
            }
            Err(err) => Err(err),
        }
    }

    fn queue_pending_release(&mut self, event: ViewerEvent) {
        self.held.record(event.clone());
        if !self.pending_releases.contains(&event) {
            self.pending_releases.push(event);
        }
    }

    fn handle_transient_event(&mut self, event: ViewerEvent) {
        match event {
            ViewerEvent::ReleaseInput => {
                for release in self.held.releases() {
                    self.queue_pending_release(release);
                }
            }
            ViewerEvent::Key { down: false, .. } | ViewerEvent::Button { down: false, .. } => {
                if self.held.contains(event.clone()) {
                    self.queue_pending_release(event);
                }
            }
            // Discard stale pointer/motion/wheel/press events during desktop transitions.
            ViewerEvent::Pointer { .. }
            | ViewerEvent::Wheel { .. }
            | ViewerEvent::TouchFrame(_)
            | ViewerEvent::TextCommit(_)
            | ViewerEvent::RelativePointer { .. }
            | ViewerEvent::Key { down: true, .. }
            | ViewerEvent::Button { down: true, .. }
            | ViewerEvent::Presented { .. }
            | ViewerEvent::RequestKeyframe { .. }
            | ViewerEvent::SendCtrlAltDel
            | ViewerEvent::KeepAlive => {}
        }
    }

    fn flush_pending_releases(&mut self) {
        if self.pending_releases.is_empty() {
            return;
        }
        let queued = std::mem::take(&mut self.pending_releases);
        let mut iter = queued.into_iter();
        while let Some(event) = iter.next() {
            let input = control_event_to_input(event.clone());
            if let Err(err) = self.run_with_rebind(|| inject_event(STREAM_INPUT_MARKER, input)) {
                if self.policy.allow_secure_desktops
                    || is_transient_desktop_error(self.policy, &err)
                {
                    self.pending_releases.push(event);
                    self.pending_releases.extend(iter);
                    break;
                }
            }
        }
    }

    fn apply(&mut self, event: ViewerEvent) -> io::Result<()> {
        self.monitor
            .clone()
            .dispatch(event, |event, target| self.apply_to(event, target))
    }

    fn apply_to(&mut self, event: ViewerEvent, target: Option<DesktopRect>) -> io::Result<()> {
        if matches!(
            event,
            ViewerEvent::Presented { .. }
                | ViewerEvent::RequestKeyframe { .. }
                | ViewerEvent::SendCtrlAltDel
                | ViewerEvent::KeepAlive
        ) {
            return Ok(());
        }
        if event == ViewerEvent::ReleaseInput {
            return self.release();
        }
        self.sync_if_due();
        if !interactive_for_policy(self.policy) {
            if self.policy.allow_secure_desktops {
                let _ = self.binder.force_rebind();
                self.last_sync = Some(Instant::now());
            }
            if !interactive_for_policy(self.policy) {
                if self.policy.allow_secure_desktops {
                    self.handle_transient_event(event);
                    return Ok(());
                }
                return Err(io::Error::other("the Windows input desktop is unavailable"));
            }
        }
        self.flush_pending_releases();
        match event {
            ViewerEvent::Pointer { x, y } => {
                let Some(active) = target else {
                    return Ok(());
                };
                let (right, bottom) = active.edges().expect("validated monitor bounds");
                let target = Rect::new(active.x, active.y, right, bottom);
                let (px, py) = active.map_pointer(x, y).expect("validated monitor bounds");
                let point = Point::new(px, py);
                let result = (|| {
                    let Some(bounds) = windows_stream_injector::point_bounds(target)? else {
                        return Ok(());
                    };
                    if !interactive_for_policy(self.policy) {
                        return Err(io::Error::other("input desktop changed"));
                    }
                    inject_desktop_point(STREAM_INPUT_MARKER, point, bounds)
                })();
                match result {
                    Ok(()) => Ok(()),
                    Err(_) if self.policy.allow_secure_desktops => {
                        // Rebind for future events, but never replay stale pointer motion
                        // across a desktop transition and never abort the QUIC session.
                        let _ = self.binder.force_rebind();
                        self.last_sync = Some(Instant::now());
                        Ok(())
                    }
                    Err(err) => Err(err),
                }
            }
            ViewerEvent::Key { down, .. } => {
                if down || self.held.contains(event.clone()) {
                    self.inject_control(event)?;
                }
                Ok(())
            }
            ViewerEvent::Button { down, .. } => {
                if self.held.contains(event.clone()) != down {
                    self.inject_control(event)?;
                }
                Ok(())
            }
            ViewerEvent::Wheel { .. }
            | ViewerEvent::RelativePointer { .. }
            | ViewerEvent::TextCommit(_)
            | ViewerEvent::TouchFrame(_) => {
                self.injector.apply(STREAM_INPUT_MARKER, &event, target)
            }
            ViewerEvent::ReleaseInput => self.release(),
            ViewerEvent::Presented { .. }
            | ViewerEvent::RequestKeyframe { .. }
            | ViewerEvent::SendCtrlAltDel
            | ViewerEvent::KeepAlive => Ok(()),
        }
    }

    fn inject_control(&mut self, event: ViewerEvent) -> io::Result<()> {
        let input = control_event_to_input(event.clone());
        let is_release = matches!(
            event,
            ViewerEvent::Key { down: false, .. } | ViewerEvent::Button { down: false, .. }
        );
        let result = if is_release {
            self.run_with_rebind(|| inject_event(STREAM_INPUT_MARKER, input))
        } else {
            inject_event(STREAM_INPUT_MARKER, input)
        };
        match result {
            Ok(()) => {
                self.held.record(event.clone());
                Ok(())
            }
            Err(_) if self.policy.allow_secure_desktops => {
                if !is_release {
                    let _ = self.binder.force_rebind();
                    self.last_sync = Some(Instant::now());
                } else {
                    self.queue_pending_release(event);
                }
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    fn release(&mut self) -> io::Result<()> {
        if self.policy.allow_secure_desktops {
            let _ = self.binder.sync();
            self.last_sync = Some(Instant::now());
        }
        self.flush_pending_releases();
        let mut failure = self.injector.release().err();
        for event in self.held.releases() {
            if let Err(error) = self.inject_control(event) {
                failure = Some(error);
            }
        }
        failure.map_or(Ok(()), Err)
    }
}

fn control_event_to_input(event: ViewerEvent) -> Input {
    match event {
        ViewerEvent::Key { usage, down } => Input::Key {
            key: PhysicalKey { page: 7, usage },
            down,
        },
        ViewerEvent::Button { button, down } => Input::Button {
            button: windows_stream_injector::button(button),
            down,
        },
        _ => unreachable!("not a held control"),
    }
}

pub(super) fn start_direct(
    monitor: ActiveMonitor,
    policy: DesktopSwitchPolicy,
    session: &super::HostSession,
) -> io::Result<super::DirectInput> {
    super::DirectInput::start(session, move || {
        let mut state = WorkerState::new(monitor, policy);
        move |event| {
            match event {
                Some(event) => state.apply(event)?,
                None => {
                    state.sync_if_due();
                    state.flush_pending_releases();
                    state.injector.refresh(state.monitor.get())?;
                }
            }
            Ok(state.injector.needs_refresh() || !state.pending_releases.is_empty())
        }
    })
}

fn run_stream_input_worker(
    monitor: ActiveMonitor,
    policy: DesktopSwitchPolicy,
    rx: std_mpsc::Receiver<StreamInputCmd>,
) {
    let mut state = WorkerState::new(monitor, policy);
    loop {
        let cmd = if !state.injector.needs_refresh() && state.pending_releases.is_empty() {
            let Ok(cmd) = rx.recv() else { break };
            cmd
        } else {
            match rx.recv_timeout(std::time::Duration::from_millis(40)) {
                Ok(cmd) => cmd,
                Err(std_mpsc::RecvTimeoutError::Disconnected) => break,
                Err(std_mpsc::RecvTimeoutError::Timeout) => {
                    state.flush_pending_releases();
                    if state.injector.refresh(state.monitor.get()).is_err() {
                        break;
                    }
                    continue;
                }
            }
        };
        match cmd {
            StreamInputCmd::Apply(event, ack) => {
                let res = state.apply(event);
                let _ = ack.send(res);
            }
            StreamInputCmd::Release(ack) => {
                let res = state.release();
                let _ = ack.send(res);
            }
            StreamInputCmd::Stop => break,
        }
    }
    let _ = state.release();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop_stream::MouseButton;

    #[test]
    fn switch_fences_entire_click_and_release_never_activates_a_candidate() {
        let target = ActiveMonitor::new((0, 0), 100, 100).unwrap();
        let pointer = ViewerEvent::Pointer { x: 0, y: 0 };
        let button = ViewerEvent::Button {
            button: MouseButton::Left,
            down: true,
        };
        let mut applied = Vec::new();
        let mut send = |event| {
            target
                .dispatch(event, |event, rect| {
                    applied.push((event, rect.map(|r| r.x)));
                    Ok(())
                })
                .unwrap()
        };
        let b = target.begin_switch();
        send(pointer.clone());
        send(button.clone());
        send(ViewerEvent::ReleaseInput);
        assert!(target.get().is_none());
        let c = target.begin_switch();
        target.commit(b, DesktopRect::new(100, 0, 100, 100));
        send(pointer.clone());
        send(button.clone());
        target.commit(c, DesktopRect::new(200, 0, 100, 100));
        send(pointer.clone());
        send(button.clone());
        assert_eq!(
            applied,
            [
                (ViewerEvent::ReleaseInput, None),
                (pointer, Some(200)),
                (button, Some(200))
            ]
        );
    }
}

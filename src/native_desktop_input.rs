pub use miocube_types::desktop_input::{DesktopInputEndReason, DesktopInputIssue};

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::PathBuf,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[cfg(any(windows, target_os = "linux", test))]
use std::collections::VecDeque;

use iroh::EndpointAddr;
use p2panda_core::VerifyingKey;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::{
    data_stream::{DataReader, DataStream, DataWriter},
    desktop_input::{
        Arrangement, Button, Crossing, Edge, EdgePosition, Input, PhysicalKey, Placement, Point,
        Rect, leaving_edge, valid_monitors,
    },
    member_service::MemberService,
    native_client::{ClientError, NativeClient},
    native_file_transfer::{DragFile, DragSelection, OwnedFileSelection},
    native_member_services::{ServiceContact, ServiceTransport},
    resources::ResourceEndpoint,
    service_policy::{Service, ServiceAccess, now},
};

mod motion;
mod perf;

#[cfg(any(windows, test))]
use crate::native_file_transfer::{DestinationBinding, DragSource, DropDestinationStorage};
#[cfg(any(windows, target_os = "linux", test))]
use crate::native_member_services::ServiceDatagramSender;
#[cfg(any(windows, test))]
use motion::{DATAGRAM_BYTES, MotionTx};
use motion::{DatagramInbox, MotionFence, MotionRx};

fn disabled(value: &bool) -> bool {
    !value
}

const WRITE_BUDGET: Duration = Duration::from_secs(1);
const SERVICE: Service = Service::DesktopInput;
const GRANT_INTERVAL: Duration = Duration::from_millis(200);
const INPUT_FRESHNESS: Duration = Duration::from_millis(600);
const FOCUS_TIMEOUT: Duration = Duration::from_secs(2);
const STANDBY_INTERVAL: Duration = Duration::from_secs(1);
const QUIET_STANDBY_INTERVAL: Duration = Duration::from_secs(10);
const MOTION_STALL_WINDOW: Duration = Duration::from_millis(150);
const ESCAPE_KEY: PhysicalKey = PhysicalKey {
    page: 7,
    usage: 0x29,
};

/// Grants use elapsed time from the receiving desktop. Both issuance and age
/// checks run on that clock, including when a transport buffers old input.
struct InputGrants {
    origin: Instant,
    issued: u64,
    valid_for: Duration,
}

impl InputGrants {
    fn new(now: Instant, round_trip: Duration) -> Self {
        Self {
            origin: now,
            issued: 0,
            // The grant first travels to the sender, even for input that was
            // captured just now. Bound the additional allowance by focus loss.
            valid_for: (INPUT_FRESHNESS + round_trip).min(FOCUS_TIMEOUT),
        }
    }

    fn issue(&mut self, now: Instant) -> u64 {
        self.issued = now.duration_since(self.origin).as_millis() as u64;
        self.issued
    }

    fn fresh(&self, grant: u64, at: Instant) -> bool {
        grant <= self.issued
            && at
                .duration_since(self.origin)
                .saturating_sub(Duration::from_millis(grant))
                < self.valid_for
    }
}

struct MotionStall {
    at: Point,
    since: Instant,
    last: Instant,
    batches: u32,
    distance: u64,
}

impl MotionStall {
    fn observe(stall: &mut Option<Self>, at: Point, delta: Point, now: Instant) -> bool {
        if stall.as_ref().is_some_and(|previous| {
            previous.at != at || now.duration_since(previous.last) > MOTION_STALL_WINDOW
        }) {
            *stall = None;
        }
        let stall = stall.get_or_insert(Self {
            at,
            since: now,
            last: now,
            batches: 0,
            distance: 0,
        });
        stall.last = now;
        stall.batches += 1;
        stall.distance += u64::from(delta.x.unsigned_abs()) + u64::from(delta.y.unsigned_abs());
        let elapsed = now.duration_since(stall.since);
        if stall.batches < 4 || stall.distance < 48 || elapsed < MOTION_STALL_WINDOW {
            return false;
        }
        let elapsed_ms = elapsed.as_millis() as u64;
        tracing::warn!(
            stuck_batches = stall.batches,
            stuck_distance = stall.distance,
            elapsed_ms,
            "desktop_input_motion_blocked"
        );
        crate::connection_coordinator::connection_diagnostic::emit_link(serde_json::json!({
            "event": "desktop_input_motion_blocked",
            "stuck_batches": stall.batches,
            "stuck_distance": stall.distance,
            "elapsed_ms": elapsed_ms,
        }));
        true
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DesktopInputStatus {
    pub capable: bool,
    pub enabled: bool,
    pub available: bool,
    pub drop_error: Option<String>,
    pub standby: BTreeSet<VerifyingKey>,
    pub suspended_for_stream: BTreeSet<VerifyingKey>,
    pub last_reason: Option<DesktopInputEndReason>,
    pub drag: DesktopDragStatus,
    pub arrangement: Option<Arrangement>,
    pub layout_version: Option<DesktopLayoutVersion>,
    /// Peers still awaiting confirmation of a layout authored here.
    pub layout_pending_peers: Option<usize>,
    pub controlling: Option<VerifyingKey>,
    pub controlled_by: Option<VerifyingKey>,
    pub permitted_members: BTreeSet<VerifyingKey>,
    pub display_sizes: BTreeMap<VerifyingKey, Vec<Rect>>,
    pub display_refresh_hz: BTreeMap<VerifyingKey, Vec<Option<u16>>>,
    pub handoff_issue: Option<(VerifyingKey, DesktopInputIssue)>,
}

pub type DesktopLayoutVersion = (u64, VerifyingKey);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DesktopDragStatus {
    #[default]
    Idle,
    Hovering,
    Transferring(usize),
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Settings {
    // Layout updates never write the policy switch. A host may seed it before
    // the first policy commit; a committed value always takes precedence.
    #[serde(default, skip_serializing)]
    enabled: bool,
    layout: Option<SavedLayout>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SavedLayout {
    revision: u64,
    author: VerifyingKey,
    arrangement: Arrangement,
}

impl SavedLayout {
    fn version(&self) -> (u64, VerifyingKey) {
        (self.revision, self.author)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Approach {
    desktop: VerifyingKey,
    edge: Edge,
    point: Point,
    monitors: Vec<Rect>,
}

impl Approach {
    fn crossing(&self, arrangement: &Arrangement) -> Option<Crossing> {
        arrangement.crossing(self.desktop, self.point, self.edge.outward(2))
    }

    fn project(
        &self,
        saved: &Arrangement,
        target: VerifyingKey,
        monitors: Vec<Rect>,
    ) -> Option<Arrangement> {
        saved.live_pair(
            self.desktop,
            target,
            self.edge,
            self.point,
            &self.monitors,
            monitors,
        )
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct EntryGeometry {
    layout: (u64, VerifyingKey),
    approach: Approach,
    #[serde(default, skip_serializing_if = "disabled")]
    motion_datagrams: bool,
}

#[derive(Serialize, Deserialize)]
enum Request {
    Describe,
    DescribeLayout,
    DescribeLayoutRevision,
    Arrange(SavedLayout),
    HoldDroppedFile {
        id: String,
    },
    DroppedFileResult {
        id: String,
    },
    TakeDroppedFile {
        id: String,
    },
    DiscardDroppedFile {
        id: String,
    },
    Enter {
        gesture: u64,
        edge: Edge,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        position: Option<EdgePosition>,
        #[serde(default)]
        file: Option<DragFile>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        geometry: Option<EntryGeometry>,
    },
    Standby {
        layout: DesktopLayoutVersion,
        #[serde(default, skip_serializing_if = "disabled")]
        quiet: bool,
    },
    EnterSelection {
        gesture: u64,
        edge: Edge,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        position: Option<EdgePosition>,
        metadata_bytes: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        geometry: Option<EntryGeometry>,
    },
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Holding,
    Monitors(Vec<Rect>),
    LayoutMonitors(Vec<Rect>),
    LayoutRevision(u64),
    Arranged,
    LayoutTooOld(u64),
    DropFinished(Result<crate::file_transfer::FileReceipt, crate::file_transfer::FileError>),
    Accepted {
        gesture: u64,
        focus: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        monitors: Option<Vec<Rect>>,
        #[serde(default, skip_serializing_if = "disabled")]
        motion_datagrams: bool,
        #[serde(default, skip_serializing_if = "disabled")]
        prepared: bool,
    },
    Rejected,
    Declined(DesktopInputIssue),
    Standby,
    QuietStandby {
        monitors: Vec<Rect>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        refresh_hz: Vec<Option<u16>>,
    },
}

#[derive(Serialize, Deserialize)]
enum Event {
    Begin {
        focus: u64,
    },
    Ready {
        focus: u64,
    },
    Commit {
        focus: u64,
        point: Point,
    },
    Aborted {
        focus: u64,
        issue: DesktopInputIssue,
        // Older receivers of this event still release on PermissionDenied.
        #[serde(default, skip_serializing_if = "disabled")]
        motion_blocked: bool,
    },
    Grant {
        focus: u64,
        grant: u64,
        resync: bool,
    },
    Resume {
        focus: u64,
        grant: u64,
        sequence: u64,
        held: HeldInput,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        motion_epoch: Option<u16>,
    },
    Ack {
        focus: u64,
        grant: u64,
    },
    Ordered {
        focus: u64,
        grant: u64,
        sequence: u64,
        input: Input,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        motion_fence: Option<MotionFence>,
    },
    Edge {
        focus: u64,
        edge: Edge,
        position: EdgePosition,
    },
    Boundary {
        focus: u64,
        approach: Option<Approach>,
    },
    Yield {
        focus: u64,
        target: VerifyingKey,
        edge: Edge,
        monitors: Vec<Rect>,
    },
    Released {
        focus: u64,
        point: Option<Point>,
    },
    Leave {
        focus: u64,
    },
}

#[cfg(any(windows, target_os = "linux", test))]
pub(crate) struct PendingReleaseQueue<T = Input> {
    events: VecDeque<T>,
}

#[cfg(any(windows, target_os = "linux", test))]
impl<T> Default for PendingReleaseQueue<T> {
    fn default() -> Self {
        Self {
            events: VecDeque::new(),
        }
    }
}

#[cfg(any(windows, target_os = "linux", test))]
impl<T: Copy> PendingReleaseQueue<T> {
    pub(crate) fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// Enforces strict FIFO release order. If earlier releases are still queued,
    /// appends `event` without attempting out-of-order injection. Returns `true`
    /// if `event` was queued (meaning retry scheduling is needed).
    pub(crate) fn release_or_queue<E>(
        &mut self,
        event: T,
        mut inject: impl FnMut(T) -> Result<(), E>,
    ) -> bool {
        if !self.events.is_empty() {
            self.events.push_back(event);
            return true;
        }
        if inject(event).is_err() {
            self.events.push_back(event);
            return true;
        }
        false
    }

    /// Attempts to inject queued events strictly in FIFO order, stopping at the
    /// first error and retaining the remaining ordered suffix. Returns `true`
    /// when the queue is completely drained.
    pub(crate) fn flush_in_order<E>(&mut self, mut inject: impl FnMut(T) -> Result<(), E>) -> bool {
        while let Some(&event) = self.events.front() {
            if inject(event).is_err() {
                break;
            }
            self.events.pop_front();
        }
        self.events.is_empty()
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct HeldInput {
    pub keys: BTreeSet<PhysicalKey>,
    pub buttons: BTreeSet<Button>,
    pub dragging: bool,
}

/// Source-side ownership at handoff. Only a verified Explorer gesture
/// transfers a locally pressed left button; its real up remains local too.
#[cfg(any(windows, target_os = "linux", test))]
pub(crate) fn can_route_presses(local_count: usize, left_drag: bool, dragging: bool) -> bool {
    if dragging {
        local_count == 1 && left_drag
    } else {
        local_count == 0
    }
}

#[cfg(any(windows, target_os = "linux", test))]
pub(crate) fn force_return(input: Input, held: impl Fn(PhysicalKey) -> bool) -> bool {
    matches!(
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
        .all(|usage| held(PhysicalKey { page: 7, usage }))
}

/// Returns `true` when `input` triggers an OS lock-screen / session-lock hotkey
/// (`Win+L` / `Super+L`, `Ctrl+Alt+L`, `Ctrl+Cmd+Q`, or HID Consumer Screen Lock
/// `page=0x0c, usage=0x019e`).
pub(crate) fn is_lock_screen_hotkey(input: Input, held: impl Fn(PhysicalKey) -> bool) -> bool {
    let Input::Key { key, down: true } = input else {
        return false;
    };
    // Dedicated HID Consumer Page AL Terminal Lock / Screensaver key.
    if key.page == 0x0c && key.usage == 0x019e {
        return true;
    }
    if key.page != 7 {
        return false;
    }
    let ctrl_held =
        held(PhysicalKey { page: 7, usage: 0xe0 }) || held(PhysicalKey { page: 7, usage: 0xe4 });
    let alt_held =
        held(PhysicalKey { page: 7, usage: 0xe2 }) || held(PhysicalKey { page: 7, usage: 0xe6 });
    let meta_held =
        held(PhysicalKey { page: 7, usage: 0xe3 }) || held(PhysicalKey { page: 7, usage: 0xe7 });
    match key.usage {
        // HID Keyboard `L`: Win/Super+L or Ctrl+Alt+L
        0x0f => meta_held || (ctrl_held && alt_held),
        // HID Keyboard `Q`: macOS Ctrl+Cmd+Q
        0x14 => ctrl_held && meta_held,
        _ => false,
    }
}

fn default_monitor_refresh_hz(monitors: &[Rect]) -> Vec<Option<u16>> {
    #[cfg(windows)]
    {
        crate::desktop_stream::WindowsCaptureHost::query_display_refresh_hz_for_rects(monitors)
    }
    #[cfg(not(windows))]
    {
        vec![None; monitors.len()]
    }
}

impl HeldInput {
    // Only release presses previously injected by this receiver. A press
    // made during the pause never becomes a fresh click or keystroke.
    pub(crate) fn releases(
        &self,
        keys: &BTreeSet<PhysicalKey>,
        buttons: &BTreeSet<Button>,
    ) -> Vec<Input> {
        buttons
            .difference(&self.buttons)
            .map(|button| Input::Button {
                button: *button,
                down: false,
            })
            .chain(keys.difference(&self.keys).map(|key| Input::Key {
                key: *key,
                down: false,
            }))
            .collect()
    }

    fn suppress(&mut self, input: Input) -> bool {
        match input {
            Input::Key { key, down: true } => self.keys.contains(&key),
            Input::Key { key, down: false } => self.keys.remove(&key),
            Input::Button { button, down: true } => self.buttons.contains(&button),
            Input::Button {
                button,
                down: false,
            } => self.buttons.remove(&button),
            _ => false,
        }
    }
}

#[cfg(any(windows, test))]
pub(crate) enum FileDragSource {
    LocalPaths(Vec<PathBuf>),
    #[allow(dead_code)]
    OpenedSelection(OwnedFileSelection),
    Companion(CompanionDragSelection),
}

#[cfg(any(windows, test))]
pub(crate) struct CompanionDragSelection {
    pub descriptor: DragSelection,
    pub source: Arc<dyn DragSource>,
}

// Focus generations start at one. Generation zero reports a local gesture
// ending before there is a route, including over the Agent capture channel.
#[cfg(windows)]
pub(crate) const LOCAL_DRAG_GESTURE: u64 = 0;

#[cfg(any(windows, target_os = "linux", test))]
pub(crate) enum Capture {
    #[cfg(any(windows, target_os = "linux"))]
    Motion {
        cursor: Point,
        delta: Point,
        left_held: bool,
    },
    #[cfg(any(windows, test))]
    FileDrag {
        cursor: Point,
        delta: Point,
        source: FileDragSource,
        live: CancellationToken,
    },
    Event {
        generation: u64,
        captured_at: Instant,
        input: Input,
    },
}

#[cfg(any(windows, target_os = "linux", test))]
impl Capture {
    fn is_motion(&self) -> bool {
        #[cfg(any(windows, target_os = "linux"))]
        if matches!(self, Self::Motion { .. }) {
            return true;
        }
        matches!(
            self,
            Self::Event {
                input: Input::Motion(_),
                ..
            }
        )
    }
}

#[cfg(any(windows, target_os = "linux", test))]
#[derive(Default)]
pub(crate) struct CaptureQueue {
    state: Mutex<CaptureQueueState>,
    ready: tokio::sync::Notify,
}

#[cfg(any(windows, target_os = "linux", test))]
#[derive(Default)]
struct CaptureQueueState {
    events: std::collections::VecDeque<Capture>,
    overflow: Option<u64>,
    #[cfg(windows)]
    armed_edge: Option<CancellationToken>,
}

#[cfg(any(windows, target_os = "linux", test))]
impl CaptureQueue {
    pub(crate) fn push(&self, event: Capture) -> bool {
        let mut state = self.state.lock().unwrap();
        #[cfg(windows)]
        if matches!(
            &event,
            Capture::Event {
                generation: LOCAL_DRAG_GESTURE,
                ..
            }
        ) && let Some(arm) = state.armed_edge.take()
        {
            arm.cancel();
        }
        #[cfg(windows)]
        if let Capture::Motion {
            cursor,
            delta,
            left_held,
        } = &event
            && let Some(Capture::Motion {
                cursor: prior,
                delta: previous,
                left_held: held,
            }) = state.events.back()
            && cursor == prior
            && held == left_held
            && (delta.x.signum(), delta.y.signum()) == (previous.x.signum(), previous.y.signum())
        {
            return true;
        }
        if state.events.len() == 256 {
            if event.is_motion() {
                return true;
            }
            let priority = match &event {
                Capture::Event { generation, .. } => Some(*generation),
                #[cfg(any(windows, target_os = "linux", test))]
                _ => None,
            };
            let obsolete_motion = state.events.iter().position(Capture::is_motion);
            if let Some(index) = obsolete_motion {
                state.events.remove(index);
            } else {
                state.overflow = priority;
                return false;
            }
        }
        state.events.push_back(event);
        self.ready.notify_one();
        true
    }

    #[cfg(windows)]
    fn track_armed_edge(&self, arm: CancellationToken) {
        let mut state = self.state.lock().unwrap();
        if state.events.iter().any(|event| {
            matches!(
                event,
                Capture::Event {
                    generation: LOCAL_DRAG_GESTURE,
                    ..
                }
            )
        }) {
            arm.cancel();
        } else {
            state.armed_edge = Some(arm);
        }
    }

    pub(crate) async fn recv(&self) -> Capture {
        loop {
            let notified = self.ready.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(event) = self.state.lock().unwrap().events.pop_front() {
                return event;
            }
            notified.await;
        }
    }

    // Drain only the events already queued behind the first motion. Leave
    // discrete input and other capture generations at the front for recv().
    fn drain_motion(&self, generation: u64, mut delta: Point) -> (Point, u64) {
        let mut state = self.state.lock().unwrap();
        let mut merged = 0;
        while let Some(Capture::Event {
            generation: next,
            input: Input::Motion(queued),
            ..
        }) = state.events.front()
        {
            if *next != generation {
                break;
            }
            delta = delta.translated(*queued);
            state.events.pop_front();
            merged += 1;
        }
        (delta, merged)
    }

    #[cfg(any(windows, target_os = "linux", test))]
    fn clear(&self) {
        self.state.lock().unwrap().events.clear();
    }

    fn overflowed(&self, generation: u64) -> bool {
        self.state.lock().unwrap().overflow.take() == Some(generation)
    }
}

/// Ok transfers the copy to Files. The receiver carries the final outcome,
/// not admission; abandoning a wait does not revoke a committed transfer.
/// OLE reserves staging in the owning process before invoking this callback.
/// Explorer binds its final directory directly without staging charges.
#[cfg(any(windows, test))]
pub(crate) type SaveDrop = Box<
    dyn FnOnce(PathBuf) -> Result<tokio::sync::oneshot::Receiver<Result<(), String>>, ClientError>
        + Send,
>;

#[cfg(any(windows, test))]
pub(crate) struct DropCallbacks {
    pub save: SaveDrop,
    #[cfg(windows)]
    pub claim: Box<dyn FnOnce() -> tokio_util::sync::DropGuard + Send>,
    pub discard: Box<dyn FnOnce() + Send>,
}

#[cfg(any(windows, test))]
pub(crate) trait IncomingDrag: Send {
    fn activate(&mut self) -> Result<(), ClientError>;
    fn release(&self, point: Point, focus: &FocusStop);
    fn release_pending(&self) -> bool;
}

#[cfg(any(windows, test))]
pub(crate) type PrepareDrop =
    futures_util::future::BoxFuture<'static, Result<Box<dyn IncomingDrag>, ClientError>>;

pub(crate) trait DesktopHost: Send + Sync {
    fn interactive(&self) -> bool;
    fn monitors(&self) -> io::Result<Vec<Rect>>;
    fn monitor_snapshot(&self) -> Arc<[Rect]> {
        self.monitors().unwrap_or_default().into()
    }
    fn monitor_refresh_hz_snapshot(&self) -> Vec<Option<u16>> {
        let monitors = self.monitor_snapshot();
        default_monitor_refresh_hz(&monitors)
    }
    fn cursor(&self) -> io::Result<Point>;
    fn capture(&self, enabled: bool);
    #[cfg(any(windows, test))]
    fn route(&self, generation: u64, cancellation: FocusStop, dragging: bool) -> bool;
    #[cfg(any(windows, test))]
    fn held_input(&self) -> (Instant, HeldInput);
    // The portable Windows agent bridge is receive-only in Linux builds.
    // Only the interactive X11 seat can originate a focus.
    #[cfg(all(target_os = "linux", not(test)))]
    fn route(&self, _: u64, _: FocusStop, _: bool) -> bool {
        false
    }
    #[cfg(all(target_os = "linux", not(test)))]
    fn held_input(&self) -> (Instant, HeldInput) {
        (Instant::now(), HeldInput::default())
    }
    fn receive_route(&self, generation: u64, cancellation: FocusStop) -> bool;
    fn resume_local(&self, generation: u64);
    /// Absolute placement for entering or returning focus, not captured motion.
    fn place(&self, point: Point) -> io::Result<()>;
    /// Motion carries relative hardware deltas; the host applies its pointer policy.
    fn inject(&self, event: Input) -> io::Result<()>;
    /// A platform may use its physical readback as the injection barrier.
    /// None means the owner must still query the actual cursor.
    fn inject_motion(&self, delta: Point) -> io::Result<Option<Point>> {
        self.inject(Input::Motion(delta))?;
        Ok(None)
    }
    fn release(&self, event: Input);
}

#[cfg(any(windows, test))]
pub(crate) trait DesktopDragHost: Send + Sync {
    fn prepare_drop(
        &self,
        selection: DragSelection,
        focus: CancellationToken,
        callbacks: DropCallbacks,
    ) -> PrepareDrop;
    fn arm_drag_edge(&self, _cursor: Point, _delta: Point) {}
    fn clear_drag_edge(&self) {}
}

/// Conn #3 acknowledges Ok immediately and forwards the eventual result
/// separately. The destination and its staging lease stay in the companion.
#[cfg(any(windows, test))]
pub(crate) type StreamDrop = Box<
    dyn FnOnce(
            Arc<dyn DropDestinationStorage>,
        ) -> Result<tokio::sync::oneshot::Receiver<Result<(), String>>, ClientError>
        + Send,
>;

#[cfg(any(windows, test))]
pub(crate) trait DragStreamAdapter: Send + Sync {
    fn prepare_streamed_drop(
        &self,
        selection: DragSelection,
        focus: CancellationToken,
        callbacks: DropCallbacks,
        receive: StreamDrop,
    ) -> PrepareDrop;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Direction {
    Outgoing,
    Incoming,
}

struct Focus {
    generation: u64,
    peer: VerifyingKey,
    direction: Direction,
    established: bool,
    stop: FocusStop,
    pressed: HeldInput,
    dragging: bool,
}

#[derive(Clone)]
pub(crate) struct FocusStop {
    token: CancellationToken,
    reason: Arc<Mutex<Option<DesktopInputEndReason>>>,
}

impl FocusStop {
    fn new(token: CancellationToken) -> Self {
        Self {
            token,
            reason: Arc::new(Mutex::new(None)),
        }
    }

    #[cfg(any(windows, test))]
    pub(crate) fn new_for_agent() -> Self {
        Self::new(CancellationToken::new())
    }

    pub(crate) fn end(&self, reason: DesktopInputEndReason) -> DesktopInputEndReason {
        let mut recorded = self.reason.lock().unwrap();
        let reason = *recorded.get_or_insert(reason);
        self.token.cancel();
        reason
    }

    #[cfg(any(windows, test))]
    pub(crate) fn cancelled(&self) -> tokio_util::sync::WaitForCancellationFuture<'_> {
        self.token.cancelled()
    }

    #[cfg(any(windows, test))]
    pub(crate) fn recorded_reason(&self) -> Option<DesktopInputEndReason> {
        *self.reason.lock().unwrap()
    }

    fn reason(&self) -> Option<DesktopInputEndReason> {
        *self.reason.lock().unwrap()
    }

    // The host can end focus outside the desktop state lock. Hold this gate
    // only while latching the release, never while starting a file task.
    #[cfg(any(windows, test))]
    pub(crate) fn while_active<T>(&self, action: impl FnOnce() -> T) -> Option<T> {
        let _guard = self.reason.lock().unwrap();
        (!self.token.is_cancelled()).then(action)
    }

    #[cfg(any(windows, target_os = "linux"))]
    pub(crate) fn is_cancelled(&self) -> bool {
        self.token.is_cancelled()
    }
}

struct Standby {
    cancel: CancellationToken,
    ready: bool,
    #[cfg(any(windows, target_os = "linux", test))]
    version: DesktopLayoutVersion,
}

struct InboundStandby<'a> {
    owner: &'a NativeDesktopInput,
    peer: VerifyingKey,
    cancel: CancellationToken,
}

impl Drop for InboundStandby<'_> {
    fn drop(&mut self) {
        let mut state = self.owner.state.lock().unwrap();
        // A cancelled registration has already been replaced or cleared.
        if !self.cancel.is_cancelled() {
            state.inbound_standby.remove(&self.peer);
        }
    }
}

struct ReleasedSelection {
    peer: VerifyingKey,
    files: OwnedFileSelection,
    released_at: Instant,
    holder: std::sync::Weak<()>,
}

impl ReleasedSelection {
    fn held_or_recent(&self) -> bool {
        self.holder.strong_count() > 0 || self.released_at.elapsed() < Duration::from_secs(30)
    }
}

#[cfg(any(windows, test))]
struct ArmedDrag {
    point: Point,
    edge: Edge,
    peers: BTreeSet<VerifyingKey>,
    cancel: CancellationToken,
}

#[cfg(windows)]
impl ArmedDrag {
    fn point_on_seam(&self, monitors: &[Rect], cursor: Point) -> Option<Point> {
        let monitor = monitors.iter().find(|rect| rect.contains(self.point))?;
        drag_edge_point(monitors, *monitor, self.edge, cursor)
    }
}

#[cfg(any(windows, test))]
struct DragGesture {
    generation: u64,
    peer: VerifyingKey,
    direction: Direction,
    cancel: CancellationToken,
    release_latched: bool,
}

#[cfg(any(windows, test))]
impl DragGesture {
    fn owns(&self, focus: &Focus) -> bool {
        self.generation == focus.generation
            && self.peer == focus.peer
            && self.direction == focus.direction
    }

    fn permitted(&self, access: &ServiceAccess) -> bool {
        drag_files_permitted(access, self.peer, self.direction)
    }
}

struct State {
    settings: Settings,
    parked_host: Option<Arc<dyn DesktopHost>>,
    host: Option<Arc<dyn DesktopHost>>,
    #[cfg(any(windows, test))]
    drag_host: Option<Arc<dyn DesktopDragHost>>,
    #[cfg(any(windows, test))]
    drag_stream_adapter: Option<Arc<dyn DragStreamAdapter>>,
    #[cfg(any(windows, test))]
    captured: Option<Arc<CaptureQueue>>,
    #[cfg(any(windows, test))]
    armed_drag: Option<ArmedDrag>,
    #[cfg(any(windows, test))]
    drag: Option<DragGesture>,
    access: Option<Arc<ServiceAccess>>,
    focus: Option<Focus>,
    next_generation: u64,
    runtime: std::sync::Weak<crate::native_client::NativeClientRuntime>,
    released: BTreeMap<String, ReleasedSelection>,
    drop_error: Option<String>,
    last_reason: Option<DesktopInputEndReason>,
    standby: BTreeMap<VerifyingKey, Standby>,
    stream_viewers: BTreeMap<VerifyingKey, usize>,
    #[cfg(any(windows, target_os = "linux", test))]
    handoffs: BTreeMap<VerifyingKey, CancellationToken>,
    inbound_standby: BTreeMap<VerifyingKey, CancellationToken>,
    drops_in_progress: usize,
    displays: BTreeMap<VerifyingKey, Vec<Rect>>,
    display_refresh_hz: BTreeMap<VerifyingKey, Vec<Option<u16>>>,
    observed_layout_revision: u64,
    layout_acks: BTreeSet<VerifyingKey>,
    layout_sync_pending: bool,
    handoff_issue: Option<(VerifyingKey, DesktopInputIssue)>,
}

pub(crate) struct NativeDesktopInput {
    path: PathBuf,
    state: Mutex<State>,
    sync_lock_screen: AtomicBool,
    layout_writer: crate::native_files::PrivateFileOwner,
    #[cfg(test)]
    before_layout_sync: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    layout_changed: tokio::sync::Notify,
    standby_changed: tokio::sync::Notify,
    #[cfg(any(windows, target_os = "linux"))]
    installation: Arc<tokio::sync::Mutex<()>>,
    stop: CancellationToken,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

pub(crate) struct DesktopInputOwner(pub(crate) Arc<NativeDesktopInput>);

#[cfg(any(windows, target_os = "linux", test))]
pub(crate) struct StreamInputSuspension {
    owner: Arc<NativeDesktopInput>,
    peer: VerifyingKey,
}

#[cfg(any(windows, target_os = "linux", test))]
impl Drop for StreamInputSuspension {
    fn drop(&mut self) {
        let mut state = self.owner.state.lock().unwrap();
        let count = state.stream_viewers.get_mut(&self.peer).unwrap();
        *count -= 1;
        if *count == 0 {
            state.stream_viewers.remove(&self.peer);
        }
    }
}

#[cfg(any(windows, target_os = "linux", test))]
struct Handoff<'a> {
    owner: &'a NativeDesktopInput,
    peer: VerifyingKey,
}

#[cfg(any(windows, target_os = "linux", test))]
impl Drop for Handoff<'_> {
    fn drop(&mut self) {
        let finished = self.owner.state.lock().unwrap().handoffs.remove(&self.peer);
        finished.expect("handoff owned by guard").cancel();
    }
}

impl Drop for DesktopInputOwner {
    fn drop(&mut self) {
        self.0.stop();
    }
}

impl NativeDesktopInput {
    pub(crate) fn open(path: PathBuf) -> Result<Arc<Self>, ClientError> {
        let enabled = path
            .parent()
            .map(crate::native_services::NativeServices::desktop_input_switch)
            .transpose()?
            .flatten();
        Self::open_with_switch(path, enabled)
    }

    pub(crate) fn open_with_switch(
        path: PathBuf,
        enabled: Option<bool>,
    ) -> Result<Arc<Self>, ClientError> {
        let mut settings: Settings = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Settings::default(),
            Err(error) => return Err(error.into()),
        };
        if let Some(enabled) = enabled {
            settings.enabled = enabled;
        }
        Ok(Arc::new(Self {
            path,
            sync_lock_screen: AtomicBool::new(false),
            layout_writer: Default::default(),
            #[cfg(test)]
            before_layout_sync: Default::default(),
            layout_changed: Default::default(),
            standby_changed: Default::default(),
            #[cfg(any(windows, target_os = "linux"))]
            installation: Default::default(),
            state: Mutex::new(State {
                settings,
                parked_host: None,
                host: None,
                #[cfg(any(windows, test))]
                drag_host: None,
                #[cfg(any(windows, test))]
                drag_stream_adapter: None,
                #[cfg(any(windows, test))]
                captured: None,
                #[cfg(any(windows, test))]
                armed_drag: None,
                #[cfg(any(windows, test))]
                drag: None,
                access: None,
                focus: None,
                next_generation: 1,
                runtime: Default::default(),
                released: BTreeMap::new(),
                drop_error: None,
                last_reason: None,
                standby: BTreeMap::new(),
                stream_viewers: BTreeMap::new(),
                #[cfg(any(windows, target_os = "linux", test))]
                handoffs: BTreeMap::new(),
                inbound_standby: BTreeMap::new(),
                drops_in_progress: 0,
                displays: BTreeMap::new(),
                display_refresh_hz: BTreeMap::new(),
                observed_layout_revision: 0,
                layout_acks: BTreeSet::new(),
                layout_sync_pending: false,
                handoff_issue: None,
            }),
            stop: CancellationToken::new(),
            tasks: Mutex::new(Vec::new()),
        }))
    }

    pub(crate) fn capability(&self) -> (bool, bool) {
        let state = self.state.lock().unwrap();
        let capable = state.host.is_some() || state.parked_host.is_some();
        (capable, capable && state.settings.enabled)
    }

    #[cfg(test)]
    pub(crate) fn attach_test_host(&self, host: Arc<dyn DesktopHost>) {
        let mut state = self.state.lock().unwrap();
        host.capture(state.settings.enabled);
        state.host = Some(host);
    }

    /// Host support, saved master switch, and live input availability.
    pub(crate) fn provider_status(&self) -> (bool, bool, bool) {
        let state = self.state.lock().unwrap();
        let host = state.host.as_ref();
        (
            host.is_some() || state.parked_host.is_some(),
            state.settings.enabled,
            state.settings.enabled && host.is_some_and(|host| host.interactive()),
        )
    }

    pub fn set_sync_lock_screen(&self, enabled: bool) {
        self.sync_lock_screen.store(enabled, Ordering::Release);
    }

    pub fn sync_lock_screen(&self) -> bool {
        self.sync_lock_screen.load(Ordering::Acquire)
    }

    pub(crate) fn should_propagate_input(
        &self,
        input: Input,
        held: impl Fn(PhysicalKey) -> bool,
    ) -> bool {
        self.sync_lock_screen() || !is_lock_screen_hotkey(input, held)
    }

    pub(crate) fn remember_display_refresh_hz(
        &self,
        peer: VerifyingKey,
        refresh_hz: &[Option<u16>],
    ) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let allowed = state
            .access
            .as_ref()
            .is_none_or(|access| peer == access.local || member_pair(access, peer));
        if allowed {
            if refresh_hz.is_empty() {
                state.display_refresh_hz.remove(&peer);
            } else {
                state.display_refresh_hz.insert(peer, refresh_hz.to_vec());
            }
        }
    }

    pub(crate) fn status(&self) -> DesktopInputStatus {
        let (local_host_and_id, mut status) = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let host = state.host.as_ref();
            let focus = state
                .focus
                .as_ref()
                .filter(|focus| focus.established && !focus.stop.token.is_cancelled());
            let local_host_and_id = state
                .access
                .as_ref()
                .zip(host)
                .map(|(access, host)| (access.local, Arc::clone(host)));
            let status = DesktopInputStatus {
                capable: host.is_some() || state.parked_host.is_some(),
                enabled: (host.is_some() || state.parked_host.is_some()) && state.settings.enabled,
                available: host.is_some_and(|host| host.interactive()),
                drop_error: state.drop_error.clone(),
                last_reason: state.last_reason,
                standby: state
                    .standby
                    .iter()
                    .filter_map(|(&peer, link)| {
                        (link.ready && !state.stream_viewers.contains_key(&peer)).then_some(peer)
                    })
                    .collect(),
                suspended_for_stream: state.stream_viewers.keys().copied().collect(),
                drag: if focus.is_some_and(|focus| focus.dragging) {
                    DesktopDragStatus::Hovering
                } else if state.drops_in_progress > 0 {
                    DesktopDragStatus::Transferring(state.drops_in_progress)
                } else {
                    DesktopDragStatus::Idle
                },
                arrangement: state
                    .settings
                    .layout
                    .as_ref()
                    .map(|layout| layout.arrangement.clone()),
                layout_version: state.settings.layout.as_ref().map(SavedLayout::version),
                layout_pending_peers: state.access.as_ref().and_then(|access| {
                    let layout = state
                        .settings
                        .layout
                        .as_ref()
                        .filter(|l| l.author == access.local)?;
                    Some(
                        layout
                            .arrangement
                            .placements()
                            .iter()
                            .filter(|p| {
                                member_pair(access, p.node) && !state.layout_acks.contains(&p.node)
                            })
                            .count(),
                    )
                }),
                controlling: focus
                    .filter(|focus| focus.direction == Direction::Outgoing)
                    .map(|focus| focus.peer),
                controlled_by: focus
                    .filter(|focus| focus.direction == Direction::Incoming)
                    .map(|focus| focus.peer),
                permitted_members: state.access.as_ref().map_or_else(BTreeSet::new, |access| {
                    access
                        .auth
                        .nodes()
                        .iter()
                        .map(|(node, _)| *node)
                        .filter(|peer| permitted(access, *peer, Direction::Incoming))
                        .collect()
                }),
                display_sizes: state.displays.clone(),
                display_refresh_hz: state.display_refresh_hz.clone(),
                handoff_issue: state.handoff_issue,
            };
            (local_host_and_id, status)
        };
        // Query OS display geometry & refresh rates outside the desktop-input
        // mutex so Win32 GDI/EnumDisplaySettings calls never stall hot input.
        if let Some((local_id, host)) = local_host_and_id {
            let local_monitors = host.monitor_snapshot().to_vec();
            let local_refresh_hz = host.monitor_refresh_hz_snapshot();
            status.display_sizes.insert(local_id, local_monitors);
            let has_measured_hz = local_refresh_hz.iter().any(Option::is_some);
            if !local_refresh_hz.is_empty()
                && (has_measured_hz || !status.display_refresh_hz.contains_key(&local_id))
            {
                status.display_refresh_hz.insert(local_id, local_refresh_hz);
            }
        }
        status
    }

    #[cfg(any(windows, target_os = "linux", test))]
    pub(crate) async fn suspend_for_stream(
        self: &Arc<Self>,
        peer: VerifyingKey,
    ) -> StreamInputSuspension {
        loop {
            let finished = {
                let mut state = self.state.lock().unwrap();
                if let Some(handoff) = state.handoffs.get(&peer) {
                    handoff.clone()
                } else {
                    *state.stream_viewers.entry(peer).or_default() += 1;
                    if state
                        .handoff_issue
                        .is_some_and(|(target, _)| target == peer)
                    {
                        state.handoff_issue = None;
                    }
                    if state.focus.as_ref().is_some_and(|focus| focus.peer == peer) {
                        Self::end_focus(state, DesktopInputEndReason::DesktopStream);
                    }
                    // The warm links remain ready when the window closes.
                    return StreamInputSuspension {
                        owner: self.clone(),
                        peer,
                    };
                }
            };
            finished.cancelled().await;
        }
    }

    #[cfg(any(windows, target_os = "linux", test))]
    fn begin_handoff(&self, peer: VerifyingKey) -> Option<Handoff<'_>> {
        let mut state = self.state.lock().unwrap();
        if state.stream_viewers.contains_key(&peer) || state.handoffs.contains_key(&peer) {
            return None;
        }
        state.handoffs.insert(peer, CancellationToken::new());
        Some(Handoff { owner: self, peer })
    }

    fn report_handoff(&self, peer: VerifyingKey, issue: DesktopInputIssue) {
        let mut state = self.state.lock().unwrap();
        if !state.stream_viewers.contains_key(&peer) && state.handoff_issue != Some((peer, issue)) {
            state.handoff_issue = Some((peer, issue));
            crate::connection_coordinator::connection_diagnostic::emit_link(serde_json::json!({
                "event": "desktop-input-handoff",
                "peer": peer,
                "result": issue,
            }));
        }
    }

    fn remember_display(&self, peer: VerifyingKey, monitors: &[Rect]) {
        if !valid_monitors(monitors) {
            return;
        }
        let mut state = self.state.lock().unwrap();
        if state
            .access
            .as_ref()
            .is_some_and(|access| member_pair(access, peer))
        {
            state.displays.insert(peer, monitors.to_vec());
            if state
                .display_refresh_hz
                .get(&peer)
                .is_some_and(|hz| hz.len() != monitors.len())
            {
                state.display_refresh_hz.remove(&peer);
            }
        }
    }

    fn end_focus(mut state: MutexGuard<'_, State>, reason: DesktopInputEndReason) -> bool {
        Self::end_focus_locked(&mut state, reason).is_some()
    }

    // Serialize release with injection. A later focus cannot acquire the host
    // until the old generation has released every input it successfully pressed.
    fn end_focus_locked(state: &mut State, reason: DesktopInputEndReason) -> Option<Direction> {
        let mut focus = state.focus.take()?;
        let reason = focus.stop.end(reason);
        #[cfg(any(windows, test))]
        {
            if state.drag.as_ref().is_some_and(|drag| drag.owns(&focus)) {
                let drag = state.drag.take().unwrap();
                // After a normal return, a latched button-up belongs to the
                // drop target. Revocation and explicit cancellation still win.
                if !drag.release_latched
                    || !matches!(
                        reason,
                        DesktopInputEndReason::PeerReleased
                            | DesktopInputEndReason::Returned
                            | DesktopInputEndReason::Disconnected
                    )
                {
                    drag.cancel.cancel();
                }
            }
            if focus.direction == Direction::Outgoing {
                Self::clear_drag_edge_locked(state);
            }
        }
        if let Some(host) = &state.host {
            Self::release_pressed(host.as_ref(), &mut focus.pressed);
            host.resume_local(focus.generation);
        }
        if focus.established {
            state.last_reason = Some(reason);
            if matches!(
                reason,
                DesktopInputEndReason::Disconnected | DesktopInputEndReason::AckTimeout
            ) && let Some(link) = state.standby.remove(&focus.peer)
            {
                link.cancel.cancel();
            }
        }
        Some(focus.direction)
    }

    fn release_pressed(host: &dyn DesktopHost, pressed: &mut HeldInput) {
        if !pressed.buttons.is_empty() {
            for down in [true, false] {
                host.release(Input::Key {
                    key: ESCAPE_KEY,
                    down,
                });
            }
            pressed.keys.remove(&ESCAPE_KEY);
        }
        for input in HeldInput::default().releases(&pressed.keys, &pressed.buttons) {
            host.release(input);
        }
        *pressed = HeldInput::default();
    }

    pub(crate) fn enforce_access(&self, access: &ServiceAccess) {
        self.enforce_shared_access(Arc::new(access.clone()));
    }

    pub(crate) fn enforce_shared_access(&self, shared: Arc<ServiceAccess>) {
        let access = shared.as_ref();
        let mut state = self.state.lock().unwrap();
        let revoked = state.focus.as_ref().is_some_and(|focus| {
            !desktop_declared(access, access.local)
                || !permitted(access, focus.peer, focus.direction)
        });
        state.released.retain(|_, file| access.can_send(file.peer));
        #[cfg(any(windows, test))]
        let revoked = {
            if state.armed_drag.as_ref().is_some_and(|armed| {
                !desktop_declared(access, access.local)
                    || armed.peers.iter().any(|&peer| {
                        !permitted(access, peer, Direction::Outgoing)
                            || !drag_files_permitted(access, peer, Direction::Outgoing)
                    })
            }) {
                Self::clear_drag_edge_locked(&mut state);
            }
            let drag_revoked = state.drag.as_ref().is_some_and(|drag| {
                state.focus.as_ref().is_some_and(|focus| drag.owns(focus))
                    && !drag.permitted(access)
            });
            // The hook can record another end reason concurrently. Files
            // revocation must cancel the drag even in that case.
            if drag_revoked {
                state.drag.as_ref().unwrap().cancel.cancel();
            }
            revoked || drag_revoked
        };
        state.displays.retain(|&peer, _| member_pair(access, peer));
        state
            .display_refresh_hz
            .retain(|&peer, _| peer == access.local || member_pair(access, peer));
        state.layout_acks.retain(|&peer| member_pair(access, peer));
        state.standby.retain(|&peer, link| {
            let keep = permitted(access, peer, Direction::Outgoing);
            if !keep {
                link.cancel.cancel();
            }
            keep
        });
        state.inbound_standby.retain(|&peer, cancel| {
            let keep = permitted(access, peer, Direction::Incoming);
            if !keep {
                cancel.cancel();
            }
            keep
        });
        state.access = Some(shared);
        self.standby_changed.notify_one();
        self.layout_changed.notify_one();
        if revoked {
            Self::end_focus(state, DesktopInputEndReason::PeerRevoked);
        }
    }

    /// Park the host without changing its saved switch or restarting its workers.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn set_suspended(&self, suspended: bool) {
        let mut state = self.state.lock().unwrap();
        self.standby_changed.notify_one();
        self.layout_changed.notify_one();
        if suspended && state.host.is_some() {
            Self::end_focus_locked(&mut state, DesktopInputEndReason::Disabled);
            for (_, link) in std::mem::take(&mut state.standby) {
                link.cancel.cancel();
            }
            for (_, cancel) in std::mem::take(&mut state.inbound_standby) {
                cancel.cancel();
            }
            #[cfg(any(windows, test))]
            {
                Self::clear_drag_edge_locked(&mut state);
                if let Some(queue) = &state.captured {
                    queue.clear();
                }
            }
            state.released.clear();
            let host = state.host.take().unwrap();
            host.capture(false);
            state.parked_host = Some(host);
        } else if !suspended && let Some(host) = state.parked_host.take() {
            host.capture(state.settings.enabled);
            state.host = Some(host);
        }
    }

    pub(crate) fn prepare_switch(
        &self,
        enabled: bool,
    ) -> Result<crate::native_services::LocalPolicyEdit<'_>, ClientError> {
        let mut state = self.state.lock().unwrap();
        let host = state
            .host
            .as_ref()
            .or(state.parked_host.as_ref())
            .cloned()
            .ok_or("desktop input is unavailable on this host")?;
        Ok(crate::native_services::LocalPolicyEdit::desktop_input(
            enabled,
            move || {
                state.settings.enabled = enabled;
                self.standby_changed.notify_one();
                state.handoff_issue = None;
                if !enabled {
                    Self::end_focus_locked(&mut state, DesktopInputEndReason::Disabled);
                }
                host.capture(enabled && state.host.is_some());
                #[cfg(any(windows, test))]
                if !enabled && state.armed_drag.is_some() {
                    Self::clear_drag_edge_locked(&mut state);
                }
            },
        ))
    }

    // Called only inside layout_writer. Neither staging, replacement nor the
    // durability fence owns the focus lock. The last check before replacement
    // is the admission point; subsequent policy changes still govern all use.
    fn publish_layout(
        &self,
        layout: SavedLayout,
        expected: Option<DesktopLayoutVersion>,
        inbound: bool,
    ) -> Result<(), ClientError> {
        let settings = Settings {
            enabled: false,
            layout: Some(layout),
        };
        let candidate = crate::native_files::PrivateReplacement::stage(
            &self.path,
            &serde_json::to_vec(&settings)?,
        )?;
        let layout = settings.layout.unwrap();
        {
            let state = self.state.lock().unwrap();
            let access = state.access.as_ref().ok_or("desktop input unavailable")?;
            if self.stop.is_cancelled()
                || state.host.is_none()
                || state.settings.layout.as_ref().map(SavedLayout::version) != expected
                || (!inbound
                    && (access.local != layout.author
                        || state.observed_layout_revision >= layout.revision))
                || (inbound && !member_pair(access, layout.author))
                || layout.arrangement.desktop(access.local).is_none()
                || layout
                    .arrangement
                    .placements()
                    .iter()
                    .any(|p| !access.member(p.node))
            {
                return Err("desktop arrangement or membership changed".into());
            }
        }
        candidate.replace()?;
        #[cfg(test)]
        if let Some(wait) = self.before_layout_sync.lock().unwrap().take() {
            wait();
        }
        // A failed directory sync can still leave the new name visible. Keep
        // live revision ordering consistent with disk but do not acknowledge it.
        let sync = crate::native_files::sync_directory(
            self.path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| std::path::Path::new(".")),
        );
        let mut state = self.state.lock().unwrap();
        state.settings.layout = Some(layout);
        state.layout_sync_pending = sync.is_err();
        state.layout_acks.clear();
        for (_, cancel) in std::mem::take(&mut state.inbound_standby) {
            cancel.cancel();
        }
        state.handoff_issue = None;
        Self::end_focus(state, DesktopInputEndReason::LayoutChanged);
        self.layout_changed.notify_one();
        self.standby_changed.notify_one();
        sync?;
        Ok(())
    }

    fn stop(&self) {
        let mut state = self.state.lock().unwrap();
        Self::end_focus_locked(&mut state, DesktopInputEndReason::Closed);
        self.stop.cancel();
        state.parked_host.take();
        state.released.clear();
        state.standby.clear();
        state.inbound_standby.clear();
        if let Some(host) = state.host.take() {
            host.capture(false);
        }
        #[cfg(any(windows, test))]
        {
            state.captured = None;
            state.drag_stream_adapter = None;
            if let Some(armed) = state.armed_drag.take() {
                armed.cancel.cancel();
            }
            let drag_host = state.drag_host.take();
            drop(state);
            if let Some(drag_host) = drag_host {
                drag_host.clear_drag_edge();
            }
        }
    }

    pub(crate) async fn close(&self) {
        self.stop();
        let tasks = std::mem::take(&mut *self.tasks.lock().unwrap());
        for task in tasks {
            let _ = task.await;
        }
    }

    #[cfg(any(windows, target_os = "linux"))]
    async fn install(
        self: &Arc<Self>,
        runtime: &Arc<crate::native_client::NativeClientRuntime>,
    ) -> Result<(), ClientError> {
        let guard = self.installation.clone().lock_owned().await;
        {
            let state = self.state.lock().unwrap();
            if state.host.is_some() || state.parked_host.is_some() {
                return Ok(());
            }
            if self.stop.is_cancelled() {
                return Err("desktop input host is closed".into());
            }
        }
        let captured = Arc::new(CaptureQueue::default());
        let events = captured.clone();
        let startup = tokio::task::spawn_blocking(move || {
            #[cfg(target_os = "linux")]
            let host = crate::linux_desktop_input::LinuxInput::start(events);
            #[cfg(windows)]
            let host = crate::windows_desktop_input::WindowsInput::start(events);
            // Cancellation must not free the installation slot beneath setup.
            (guard, host)
        });
        let (_guard, host) = tokio::select! {
            _ = self.stop.cancelled() => return Err("desktop input host is closed".into()),
            result = startup => result?,
        };
        let host = Arc::new(host?);
        #[cfg(target_os = "linux")]
        {
            let mut state = self.state.lock().unwrap();
            if state.host.is_some() || state.parked_host.is_some() {
                return Ok(());
            }
            if self.stop.is_cancelled() {
                return Err("desktop input host is closed".into());
            }
            host.capture(state.settings.enabled);
            state.runtime = Arc::downgrade(runtime);
            state.host = Some(host);
            self.tasks.lock().unwrap().extend([
                tokio::spawn(
                    self.clone()
                        .linux_capture_loop(runtime.resources.clone(), captured),
                ),
                tokio::spawn(self.clone().maintain_layout(Arc::downgrade(runtime))),
                tokio::spawn(self.clone().maintain_standby(runtime.resources.clone())),
            ]);
            Ok(())
        }
        #[cfg(windows)]
        {
            self.install_with_hosts(runtime, captured, host.clone(), Some(host))
        }
    }

    #[cfg(any(windows, test))]
    pub(crate) fn install_with_hosts(
        self: &Arc<Self>,
        runtime: &Arc<crate::native_client::NativeClientRuntime>,
        captured: Arc<CaptureQueue>,
        host: Arc<dyn DesktopHost>,
        drag_host: Option<Arc<dyn DesktopDragHost>>,
    ) -> Result<(), ClientError> {
        let mut state = self.state.lock().unwrap();
        if state.host.is_some() || state.parked_host.is_some() {
            return Ok(());
        }
        if self.stop.is_cancelled() {
            return Err("desktop input host is closed".into());
        }
        host.capture(state.settings.enabled);
        state.runtime = Arc::downgrade(runtime);
        state.host = Some(host);
        state.drag_host = drag_host;
        state.captured = Some(captured.clone());
        self.tasks.lock().unwrap().extend([
            #[cfg(windows)]
            tokio::spawn(Arc::clone(self).capture_loop(runtime.resources.clone(), captured)),
            tokio::spawn(Arc::clone(self).maintain_layout(Arc::downgrade(runtime))),
            tokio::spawn(Arc::clone(self).maintain_standby(runtime.resources.clone())),
        ]);
        Ok(())
    }

    #[cfg(any(windows, test))]
    #[allow(dead_code)]
    pub(crate) fn set_drag_host(&self, drag_host: Option<Arc<dyn DesktopDragHost>>) {
        let mut state = self.state.lock().unwrap();
        if matches!((&state.drag_host, &drag_host), (Some(old), Some(new)) if Arc::ptr_eq(old, new))
        {
            return;
        }
        if let Some(drag) = &state.drag
            && state.focus.as_ref().is_some_and(|focus| drag.owns(focus))
        {
            drag.cancel.cancel();
            Self::end_focus_locked(&mut state, DesktopInputEndReason::Disconnected);
        }
        if let Some(armed) = state.armed_drag.take() {
            armed.cancel.cancel();
        }
        let previous = std::mem::replace(&mut state.drag_host, drag_host);
        if let Some(previous) = previous {
            previous.clear_drag_edge();
        }
    }

    #[cfg(any(windows, test))]
    fn clear_drag_edge_locked(state: &mut State) {
        if let Some(armed) = state.armed_drag.take() {
            armed.cancel.cancel();
        }
        if let Some(drag_host) = &state.drag_host {
            drag_host.clear_drag_edge();
        }
    }

    #[cfg(any(windows, test))]
    fn clear_drag_edge(&self) {
        Self::clear_drag_edge_locked(&mut self.state.lock().unwrap());
    }

    #[cfg(any(windows, test))]
    pub(crate) fn set_drag_stream_adapter(&self, adapter: Arc<dyn DragStreamAdapter>) {
        self.state.lock().unwrap().drag_stream_adapter = Some(adapter);
    }

    #[cfg(any(windows, test))]
    #[allow(dead_code)]
    pub(crate) fn has_drag_host(&self) -> bool {
        self.state.lock().unwrap().drag_host.is_some()
    }

    #[cfg(any(windows, test))]
    #[allow(dead_code)]
    pub(crate) fn push_file_drag(
        &self,
        cursor: Point,
        delta: Point,
        source: FileDragSource,
        live: CancellationToken,
    ) -> bool {
        let captured = self.state.lock().unwrap().captured.clone();
        captured.is_some_and(|queue| {
            queue.push(Capture::FileDrag {
                cursor,
                delta,
                source,
                live,
            })
        })
    }

    fn host_and_access(&self) -> Result<(Arc<dyn DesktopHost>, Arc<ServiceAccess>), ClientError> {
        let state = self.state.lock().unwrap();
        let host = state
            .host
            .clone()
            .filter(|host| host.interactive())
            .ok_or("desktop input is unavailable on this desktop")?;
        let access = state
            .access
            .clone()
            .filter(|access| access.member(access.local))
            .ok_or("desktop input requires membership")?;
        Ok((host, access))
    }

    fn reserve(
        self: &Arc<Self>,
        peer: VerifyingKey,
        direction: Direction,
    ) -> Result<Lease, DesktopInputIssue> {
        use DesktopInputIssue::*;
        let mut state = self.state.lock().unwrap();
        let host = state
            .host
            .clone()
            .filter(|host| host.interactive())
            .ok_or(Unavailable)?;
        let access = state.access.as_ref().ok_or(PermissionDenied)?;
        if !state.settings.enabled || !desktop_declared(access, access.local) {
            return Err(Unavailable);
        }
        if !permitted(access, peer, direction) {
            return Err(PermissionDenied);
        }
        if state.stream_viewers.contains_key(&peer) || state.focus.is_some() {
            return Err(Busy);
        }
        let layout = state.settings.layout.clone().ok_or(LayoutChanged)?;
        let arrangement = layout.arrangement.clone();
        if arrangement.desktop(access.local).is_none() || arrangement.desktop(peer).is_none() {
            return Err(LayoutChanged);
        }
        let local = access.local;
        let generation = state.next_generation;
        state.next_generation = generation.checked_add(1).ok_or(Unavailable)?;
        let stop = FocusStop::new(self.stop.child_token());
        #[cfg(any(windows, test))]
        if direction == Direction::Incoming && state.armed_drag.is_some() {
            Self::clear_drag_edge_locked(&mut state);
        }
        state.focus = Some(Focus {
            generation,
            peer,
            direction,
            established: false,
            stop: stop.clone(),
            pressed: HeldInput::default(),
            dragging: false,
        });
        #[cfg(any(windows, test))]
        let drag_host = state.drag_host.clone();
        Ok(Lease {
            owner: self.clone(),
            host,
            #[cfg(any(windows, test))]
            drag_host,
            generation,
            local,
            peer,
            stop,
            layout,
            arrangement,
        })
    }

    async fn arrange(
        self: &Arc<Self>,
        resources: &ResourceEndpoint,
        peer: VerifyingKey,
        edge: Edge,
        offset: i32,
    ) -> Result<(), ClientError> {
        let (host, access) = self.host_and_access()?;
        if !member_pair(&access, peer) {
            return Err("arrange a current member desktop".into());
        }
        let saved = self.state.lock().unwrap().settings.layout.clone();
        let expected = saved.as_ref().map(SavedLayout::version);
        let monitors = describe_display(resources, peer, false, false).await?;
        self.remember_display(peer, &monitors);
        let mut placements = saved
            .as_ref()
            .map_or_else(Vec::new, |layout| layout.arrangement.placements().to_vec());
        let local = placements
            .iter()
            .find(|placement| placement.node == access.local)
            .cloned()
            .unwrap_or(Placement {
                node: access.local,
                offset: Point::default(),
                monitors: host.monitors()?,
            });
        let remote = Placement::beside(peer, monitors, &local, edge, offset)
            .ok_or("invalid display offset")?;
        placements.retain(|placement| placement.node != access.local && placement.node != peer);
        placements.extend([local, remote]);
        let arrangement = Arrangement::new(placements)?;
        self.save_arrangement(resources, expected, arrangement)
            .await
            .map(|_| ())
    }

    async fn save_arrangement(
        self: &Arc<Self>,
        resources: &ResourceEndpoint,
        expected: Option<DesktopLayoutVersion>,
        arrangement: Arrangement,
    ) -> Result<DesktopLayoutVersion, ClientError> {
        let (_, access) = self.host_and_access()?;
        if arrangement.desktop(access.local).is_none()
            || !arrangement
                .placements()
                .iter()
                .all(|p| access.member(p.node))
        {
            return Err("屏幕布局需要包含本机和当前网络的设备。".into());
        }
        let peers = || {
            arrangement
                .placements()
                .iter()
                .filter(|p| p.node != access.local)
        };
        // Ask the proposed participants, independent of who is in their
        // existing arrangements. Old or offline peers need not answer for a
        // two-device layout to be saved locally.
        let revisions = futures_util::future::join_all(peers().map(|p| async move {
            tokio::time::timeout(FOCUS_TIMEOUT, read_layout_revision(resources, p.node))
                .await
                .ok()
                .and_then(Result::ok)
        }));
        let compatibility = async {
            if arrangement.placements().len() <= 2 {
                return true;
            }
            futures_util::future::join_all(
                peers().map(|p| describe_display(resources, p.node, true, false)),
            )
            .await
            .into_iter()
            .all(|response| response.is_ok())
        };
        let (revisions, compatible) = tokio::join!(revisions, compatibility);
        if !compatible {
            return Err("保存多设备布局前，请让布局内的设备上线并升级 MioCube。".into());
        }
        let owner = self.clone();
        self.layout_writer
            .run(move || owner.commit_local(expected, arrangement, revisions))
            .await?
    }

    fn commit_local(
        &self,
        expected: Option<DesktopLayoutVersion>,
        arrangement: Arrangement,
        revisions: Vec<Option<u64>>,
    ) -> Result<DesktopLayoutVersion, ClientError> {
        let mut state = self.state.lock().unwrap();
        state.observed_layout_revision = revisions
            .into_iter()
            .flatten()
            .fold(state.observed_layout_revision, u64::max);
        let access = state
            .access
            .as_ref()
            .filter(|access| {
                arrangement.desktop(access.local).is_some()
                    && arrangement
                        .placements()
                        .iter()
                        .all(|p| access.member(p.node))
            })
            .ok_or("desktop membership changed")?;
        if state.settings.layout.as_ref().map(SavedLayout::version) != expected {
            return Err("屏幕布局已在另一台设备上更改，请重新打开布局后再保存。".into());
        }
        let revision = state
            .settings
            .layout
            .as_ref()
            .map_or(0, |layout| layout.revision)
            .max(state.observed_layout_revision)
            .checked_add(1)
            .ok_or("desktop arrangement revision exhausted")?;
        let committed = (revision, access.local);
        let layout = SavedLayout {
            revision,
            author: access.local,
            arrangement,
        };
        drop(state);
        self.publish_layout(layout, expected, false)?;
        Ok(committed)
    }

    async fn accept_layout(
        self: &Arc<Self>,
        peer: VerifyingKey,
        layout: SavedLayout,
    ) -> Result<Reply, ClientError> {
        let owner = self.clone();
        self.layout_writer
            .run(move || owner.commit_inbound(peer, layout))
            .await?
    }

    fn commit_inbound(
        &self,
        peer: VerifyingKey,
        mut layout: SavedLayout,
    ) -> Result<Reply, ClientError> {
        let mut state = self.state.lock().unwrap();
        let access = state
            .access
            .as_ref()
            .filter(|access| state.host.is_some() && member_pair(access, peer))
            .ok_or("desktop arrangement requires membership")?;
        if layout.author != peer
            || layout.revision == 0
            || layout.arrangement.desktop(peer).is_none()
            || layout.arrangement.desktop(access.local).is_none()
            || layout
                .arrangement
                .placements()
                .iter()
                .any(|placement| !access.member(placement.node))
        {
            return Err("invalid desktop arrangement author or participants".into());
        }
        layout.arrangement = Arrangement::new(layout.arrangement.placements().to_vec())?;
        if let Some(current) = &state.settings.layout
            && current.version() >= layout.version()
        {
            // A lost acknowledgment can make an exact duplicate arrive.
            return Ok(
                if current.version() == layout.version()
                    && current.arrangement == layout.arrangement
                {
                    if state.layout_sync_pending {
                        drop(state);
                        crate::native_files::sync_directory(
                            self.path
                                .parent()
                                .filter(|p| !p.as_os_str().is_empty())
                                .unwrap_or_else(|| std::path::Path::new(".")),
                        )?;
                        state = self.state.lock().unwrap();
                        state.layout_sync_pending = false;
                        self.layout_changed.notify_one();
                        if self.stop.is_cancelled()
                            || state.host.is_none()
                            || !state.access.as_ref().is_some_and(|access| {
                                member_pair(access, peer)
                                    && layout
                                        .arrangement
                                        .placements()
                                        .iter()
                                        .all(|p| access.member(p.node))
                            })
                        {
                            return Err("desktop arrangement or membership changed".into());
                        }
                    }
                    Reply::Arranged
                } else {
                    Reply::LayoutTooOld(current.revision)
                },
            );
        }
        let expected = state.settings.layout.as_ref().map(SavedLayout::version);
        drop(state);
        self.publish_layout(layout, expected, true)?;
        Ok(Reply::Arranged)
    }

    #[cfg(any(windows, target_os = "linux", test))]
    async fn maintain_layout(
        self: Arc<Self>,
        runtime: std::sync::Weak<crate::native_client::NativeClientRuntime>,
    ) {
        let mut revision = None;
        let mut synchronized = BTreeSet::new();
        let mut retry = true;
        loop {
            let expiry = {
                let state = self.state.lock().unwrap();
                !state.released.is_empty()
            };
            tokio::select! {
                _ = self.stop.cancelled() => return,
                _ = self.layout_changed.notified() => {},
                _ = tokio::time::sleep(Duration::from_secs(3)), if retry || expiry => {},
            }
            retry = false;
            let (version, jobs) = {
                let mut state = self.state.lock().unwrap();
                state.released.retain(|_, f| f.held_or_recent());
                let (Some(access), Some(layout)) = (&state.access, &state.settings.layout) else {
                    continue;
                };
                if state.host.is_none() || !access.member(access.local) || state.layout_sync_pending
                {
                    continue;
                }
                let current = (
                    layout.version(),
                    access
                        .ledger
                        .declaration(access.local, SERVICE)
                        .map(|d| d.revision),
                    access.ledger.rule(access.local, SERVICE).revision,
                );
                if revision != Some(current) {
                    revision = Some(current);
                    synchronized.clear();
                }
                synchronized.retain(|peer| member_pair(access, *peer));
                let jobs = layout
                    .arrangement
                    .placements()
                    .iter()
                    .filter_map(|placement| {
                        let peer = placement.node;
                        if !member_pair(access, peer) {
                            return None;
                        }
                        let delivery = (layout.author == access.local
                            && !state.layout_acks.contains(&peer))
                        .then(|| Request::Arrange(layout.clone()));
                        let sync = !synchronized.contains(&peer);
                        (delivery.is_some() || sync).then_some((peer, delivery, sync))
                    })
                    .collect::<Vec<_>>();
                (layout.version(), jobs)
            };
            if jobs.is_empty() {
                continue;
            }
            let Some(active) = runtime.upgrade() else {
                return;
            };
            let runtime = &active;
            let owner = &self;
            // Each placement appears once. Record each response immediately,
            // even while another participant is still connecting.
            let batch = futures_util::future::join_all(jobs.into_iter().map(
                |(peer, request, sync)| async move {
                    let mut acknowledged = request.is_none();
                    if let Some(request) = request {
                        let deliver = async {
                            let mut session = connect(&runtime.resources, peer).await?;
                            session.write_control(&request).await?;
                            Ok::<_, ClientError>(session.read_control::<Reply>().await?)
                        };
                        if let Ok(Ok(reply)) =
                            tokio::time::timeout(Duration::from_secs(4), deliver).await
                        {
                            let mut state = owner.state.lock().unwrap();
                            if state.settings.layout.as_ref().map(SavedLayout::version)
                                == Some(version)
                                && state.access.as_ref().is_some_and(|a| member_pair(a, peer))
                            {
                                match reply {
                                    Reply::LayoutTooOld(revision) => {
                                        state.observed_layout_revision =
                                            state.observed_layout_revision.max(revision);
                                    }
                                    Reply::Arranged => {
                                        state.layout_acks.insert(peer);
                                        acknowledged = true;
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    let synced = if sync && let Ok(address) = member_address(peer) {
                        runtime
                            .sync_full_services(address, crate::resources::ContactClass::Background)
                            .await
                            .is_ok()
                    } else {
                        !sync
                    };
                    (peer, acknowledged, synced)
                },
            ));
            tokio::pin!(batch);
            loop {
                tokio::select! {
                    _ = self.stop.cancelled() => return,
                    _ = self.layout_changed.notified() => {
                        let state = self.state.lock().unwrap();
                        if state.host.is_none() || state.settings.layout.as_ref().map(SavedLayout::version) != Some(version) {
                            self.layout_changed.notify_one();
                            break;
                        }
                        retry = true;
                    }
                    results = &mut batch => {
                        for (peer, acknowledged, synced) in results {
                            retry |= !acknowledged || !synced;
                            if synced {
                                synchronized.insert(peer);
                            }
                        }
                        break;
                    }
                }
            }
        }
    }

    #[cfg(any(windows, target_os = "linux", test))]
    async fn maintain_standby(self: Arc<Self>, resources: Arc<ResourceEndpoint>) {
        let mut tick = tokio::time::interval(STANDBY_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut connections = tokio::task::JoinSet::new();
        let mut geometry = None;
        let mut adjacent = Vec::new();
        loop {
            tokio::select! {
                _ = self.stop.cancelled() => return,
                Some(_) = connections.join_next(), if !connections.is_empty() => continue,
                _ = tick.tick() => {},
                _ = self.standby_changed.notified() => {},
            }
            let mut state = self.state.lock().unwrap();
            let wanted = (|| {
                if !state.settings.enabled || !state.host.as_ref()?.interactive() {
                    return None;
                }
                let access = state.access.as_ref()?;
                let layout = state.settings.layout.as_ref()?;
                let key = (layout.version(), access.local);
                if geometry != Some(key) {
                    geometry = Some(key);
                    adjacent.clear();
                    adjacent.extend(
                        layout
                            .arrangement
                            .placements()
                            .iter()
                            .map(|p| p.node)
                            .filter(|&peer| {
                                [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom]
                                    .into_iter()
                                    .any(|edge| {
                                        layout.arrangement.shares_side(access.local, peer, edge)
                                    })
                            }),
                    );
                }
                // Access can expire with wall time even without a publication.
                Some((layout.version(), access.clone()))
            })();
            state.standby.retain(|peer, link| {
                let keep = wanted.as_ref().is_some_and(|(version, access)| {
                    *version == link.version
                        && adjacent.contains(peer)
                        && permitted(access, *peer, Direction::Outgoing)
                });
                if !keep {
                    link.cancel.cancel();
                }
                keep
            });
            let Some((version, access)) = wanted else {
                continue;
            };
            for &peer in &adjacent {
                if state.standby.contains_key(&peer)
                    || !permitted(&access, peer, Direction::Outgoing)
                {
                    continue;
                }
                state.standby.entry(peer).or_insert_with(|| {
                    let cancel = self.stop.child_token();
                    connections.spawn(self.clone().standby_stream(
                        resources.clone(),
                        peer,
                        version,
                        cancel.clone(),
                    ));
                    Standby {
                        cancel,
                        ready: false,
                        version,
                    }
                });
            }
        }
    }

    #[cfg(any(windows, target_os = "linux", test))]
    fn clear_layout_ack_if_current(
        &self,
        peer: VerifyingKey,
        version: DesktopLayoutVersion,
        cancel: &CancellationToken,
    ) {
        let mut state = self.state.lock().unwrap();
        if cancel.is_cancelled() {
            return;
        }
        if state
            .settings
            .layout
            .as_ref()
            .is_some_and(|current| current.version() == version)
        {
            if state.layout_acks.remove(&peer) {
                self.layout_changed.notify_one();
            }
        }
    }

    #[cfg(any(windows, target_os = "linux", test))]
    async fn standby_stream(
        self: Arc<Self>,
        resources: Arc<ResourceEndpoint>,
        peer: VerifyingKey,
        layout: DesktopLayoutVersion,
        cancel: CancellationToken,
    ) {
        let exchange = async {
            let (mut stream, interval) = tokio::time::timeout(FOCUS_TIMEOUT, async {
                let mut stream = connect(&resources, peer).await?;
                stream
                    .write_control(&Request::Standby {
                        layout,
                        quiet: true,
                    })
                    .await?;
                let reply: Reply = stream.read_control().await?;
                let interval = match reply {
                    Reply::Standby => STANDBY_INTERVAL,
                    Reply::QuietStandby {
                        monitors,
                        refresh_hz,
                    } => {
                        self.remember_display(peer, &monitors);
                        if !refresh_hz.is_empty() {
                            self.remember_display_refresh_hz(peer, &refresh_hz);
                        }
                        QUIET_STANDBY_INTERVAL
                    }
                    Reply::Declined(DesktopInputIssue::LayoutChanged) => {
                        self.clear_layout_ack_if_current(peer, layout, &cancel);
                        return Err(DesktopInputIssue::LayoutChanged.into());
                    }
                    _ => return Err(DesktopInputIssue::Unavailable.into()),
                };
                Ok::<_, ClientError>((stream, interval))
            })
            .await??;
            {
                let mut state = self.state.lock().unwrap();
                if cancel.is_cancelled() {
                    return Ok::<(), ClientError>(());
                }
                state.standby.get_mut(&peer).expect("current standby").ready = true;
            }
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(interval) => {},
                    _ = stream.read_control::<()>() => return Err("standby stream ended".into()),
                }
                tokio::time::timeout(FOCUS_TIMEOUT, async {
                    stream.write_control(&()).await?;
                    stream.read_control::<()>().await
                })
                .await??;
            }
        };
        tokio::select! {
            _ = cancel.cancelled() => {},
            _ = exchange => {},
        }
        let mut state = self.state.lock().unwrap();
        if !cancel.is_cancelled() {
            state.standby.remove(&peer);
        }
    }

    fn register_inbound_standby(
        &self,
        peer: VerifyingKey,
        version: DesktopLayoutVersion,
    ) -> Result<InboundStandby<'_>, Reply> {
        let mut state = self.state.lock().unwrap();
        if self.stop.is_cancelled() {
            return Err(Reply::Rejected);
        }
        if let Some(rejection) = Self::standby_rejection(&state, peer, version) {
            return Err(rejection);
        }
        let cancel = self.stop.child_token();
        if let Some(previous) = state.inbound_standby.insert(peer, cancel.clone()) {
            previous.cancel();
        }
        Ok(InboundStandby {
            owner: self,
            peer,
            cancel,
        })
    }

    fn standby_rejection(
        state: &State,
        peer: VerifyingKey,
        version: DesktopLayoutVersion,
    ) -> Option<Reply> {
        if !state.settings.enabled || !state.host.as_ref().is_some_and(|host| host.interactive()) {
            return Some(Reply::Rejected);
        }
        let Some(access) = state.access.as_ref() else {
            return Some(Reply::Rejected);
        };
        if !permitted(access, peer, Direction::Incoming) {
            return Some(Reply::Rejected);
        }
        let Some(layout) = state.settings.layout.as_ref() else {
            return Some(Reply::Declined(DesktopInputIssue::LayoutChanged));
        };
        if layout.version() != version {
            return Some(Reply::Declined(DesktopInputIssue::LayoutChanged));
        }
        if ![Edge::Left, Edge::Right, Edge::Top, Edge::Bottom]
            .into_iter()
            .any(|edge| layout.arrangement.shares_side(access.local, peer, edge))
        {
            return Some(Reply::Rejected);
        }
        None
    }

    fn accepts_standby(state: &State, peer: VerifyingKey, version: DesktopLayoutVersion) -> bool {
        Self::standby_rejection(state, peer, version).is_none()
    }

    #[cfg(target_os = "linux")]
    async fn linux_capture_loop(
        self: Arc<Self>,
        resources: Arc<ResourceEndpoint>,
        captured: Arc<CaptureQueue>,
    ) {
        loop {
            let event = tokio::select! {
                _ = self.stop.cancelled() => return,
                event = captured.recv() => event,
            };
            let Capture::Motion {
                cursor,
                delta,
                left_held: false,
            } = event
            else {
                continue;
            };
            let (layout, approach) = {
                let state = self.state.lock().unwrap();
                let (Some(host), Some(layout), Some(access)) =
                    (&state.host, &state.settings.layout, &state.access)
                else {
                    continue;
                };
                if !state.settings.enabled || state.focus.is_some() {
                    continue;
                }
                let monitors = host.monitor_snapshot();
                let Some((edge, _, _)) = leaving_edge(&monitors, cursor, delta) else {
                    continue;
                };
                (
                    layout.clone(),
                    Approach {
                        desktop: access.local,
                        edge,
                        point: cursor,
                        monitors: monitors.to_vec(),
                    },
                )
            };
            let target =
                match select_neighbour(&resources, &self, &layout.arrangement, &approach).await {
                    Ok(Some(peer)) => peer,
                    Ok(None) => continue,
                    Err((peer, issue)) => {
                        self.report_handoff(peer, issue);
                        continue;
                    }
                };
            match self.reserve(target, Direction::Outgoing) {
                Ok(lease) if lease.layout.version() == layout.version() => {
                    let generation = lease.generation;
                    if let Err(error) = lease
                        .control_with_selection(&resources, approach, &captured, None, None)
                        .await
                    {
                        self.report_handoff(target, handoff_issue(&error));
                    }
                    if captured.overflowed(generation) {
                        self.report_handoff(target, DesktopInputIssue::InputQueueFull);
                    }
                }
                Ok(_) => self.report_handoff(target, DesktopInputIssue::LayoutChanged),
                Err(issue) => self.report_handoff(target, issue),
            }
            captured.clear();
        }
    }

    #[cfg(windows)]
    async fn capture_loop(
        self: Arc<Self>,
        resources: Arc<ResourceEndpoint>,
        captured: Arc<CaptureQueue>,
    ) {
        loop {
            let event = tokio::select! {
                _ = self.stop.cancelled() => break,
                event = captured.recv() => event,
            };
            let (layout, local, cursor, edge, monitors, held, source, arm) = {
                let mut state = self.state.lock().unwrap();
                if state
                    .armed_drag
                    .as_ref()
                    .is_some_and(|arm| arm.cancel.is_cancelled())
                {
                    Self::clear_drag_edge_locked(&mut state);
                }
                let context = if state.settings.enabled && state.focus.is_none() {
                    state
                        .host
                        .clone()
                        .zip(state.settings.layout.as_ref().map(SavedLayout::version))
                        .zip(state.access.as_ref().map(|access| access.local))
                } else {
                    if state.armed_drag.is_some() {
                        Self::clear_drag_edge_locked(&mut state);
                    }
                    None
                };
                let Some(((host, version), local)) = context else {
                    continue;
                };
                let monitors = host.monitor_snapshot();
                let (cursor, delta, held, source, arm) = match event {
                    Capture::Motion {
                        cursor,
                        delta,
                        left_held,
                    } => {
                        if state.armed_drag.as_ref().is_some_and(|armed| {
                            !left_held || armed.point_on_seam(&monitors, cursor).is_none()
                        }) {
                            Self::clear_drag_edge_locked(&mut state);
                        }
                        (cursor, delta, left_held, None, None)
                    }
                    Capture::FileDrag {
                        cursor,
                        delta,
                        source,
                        live,
                    } => {
                        let Some(armed) = &state.armed_drag else {
                            continue;
                        };
                        if live.is_cancelled() || armed.point_on_seam(&monitors, cursor).is_none() {
                            continue;
                        }
                        // GetData may have completed after more motion along
                        // this same gesture. Use the latest armed seam point.
                        (
                            armed.point,
                            delta,
                            true,
                            Some((source, live)),
                            Some(armed.cancel.clone()),
                        )
                    }
                    Capture::Event { .. } => continue,
                };
                let boundary = state
                    .armed_drag
                    .as_ref()
                    .and_then(|armed| {
                        armed
                            .point_on_seam(&monitors, cursor)
                            .map(|point| (armed.edge, point))
                    })
                    .or_else(|| {
                        if source.is_some() {
                            return None;
                        }
                        let (edge, _, _) = leaving_edge(&monitors, cursor, delta)?;
                        leaving_edge(&monitors, cursor, edge.outward(2))
                            .is_some_and(|(actual, _, _)| actual == edge)
                            .then_some((edge, cursor))
                    });
                let Some((edge, point)) = boundary else {
                    continue;
                };
                let Some(layout) = state
                    .settings
                    .layout
                    .as_ref()
                    .filter(|l| l.version() == version)
                else {
                    continue;
                };
                (
                    layout.clone(),
                    local,
                    point,
                    edge,
                    monitors,
                    held,
                    source,
                    arm,
                )
            };
            let delta = edge.outward(2);
            let approach = Approach {
                desktop: local,
                edge,
                point: cursor,
                monitors: monitors.to_vec(),
            };
            if held && source.is_none() {
                let mut state = self.state.lock().unwrap();
                if !state.settings.enabled
                    || state.host.is_none()
                    || state.focus.is_some()
                    || state.settings.layout.as_ref().map(SavedLayout::version)
                        != Some(layout.version())
                {
                    continue;
                }
                let peers: BTreeSet<_> = neighbours(&layout.arrangement, &approach)
                    .filter(|&peer| {
                        !state.stream_viewers.contains_key(&peer)
                            && state.access.as_ref().is_some_and(|access| {
                                permitted(access, peer, Direction::Outgoing)
                                    && drag_files_permitted(access, peer, Direction::Outgoing)
                            })
                    })
                    .collect();
                if let Some(drag_host) = state.drag_host.clone().filter(|_| !peers.is_empty()) {
                    if state
                        .armed_drag
                        .as_ref()
                        .is_some_and(|armed| armed.edge != edge)
                    {
                        Self::clear_drag_edge_locked(&mut state);
                    }
                    let armed = state.armed_drag.get_or_insert_with(|| ArmedDrag {
                        point: cursor,
                        edge,
                        peers: BTreeSet::new(),
                        cancel: CancellationToken::new(),
                    });
                    armed.point = cursor;
                    armed.peers = peers;
                    captured.track_armed_edge(armed.cancel.clone());
                    if !armed.cancel.is_cancelled() {
                        drag_host.arm_drag_edge(cursor, delta);
                    }
                } else if state.armed_drag.is_some() {
                    Self::clear_drag_edge_locked(&mut state);
                }
                continue;
            }
            let selected = tokio::select! {
                biased;
                _ = cancelled_if_present(&arm) => {
                    self.clear_drag_edge();
                    continue;
                }
                selected = select_neighbour(&resources, &self, &layout.arrangement, &approach) => selected,
            };
            let target = match selected {
                Ok(Some(peer)) => peer,
                Ok(None) => continue,
                Err((peer, issue)) => {
                    self.report_handoff(peer, issue);
                    continue;
                }
            };
            if held
                && !self
                    .state
                    .lock()
                    .unwrap()
                    .access
                    .as_ref()
                    .is_some_and(|access| drag_files_permitted(access, target, Direction::Outgoing))
            {
                self.report_handoff(target, DesktopInputIssue::PermissionDenied);
                continue;
            }
            let file = if let Some((source, live)) = source {
                let service_drag = self.state.lock().unwrap().drag_stream_adapter.is_some();
                let file = match source {
                    FileDragSource::LocalPaths(paths) if !service_drag => {
                        if drag_metadata_budget(&paths).is_err() || live.is_cancelled() {
                            continue;
                        }
                        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
                        let opened = tokio::select! {
                            biased;
                            _ = cancelled_if_present(&arm) => {
                                cancelled.store(true, std::sync::atomic::Ordering::Release);
                                self.clear_drag_edge();
                                continue;
                            }
                            _ = live.cancelled() => {
                                cancelled.store(true, std::sync::atomic::Ordering::Release);
                                continue;
                            }
                            opened = OwnedFileSelection::open_cancellable(paths, cancelled.clone()) => opened,
                        };
                        let Ok(file) = opened else {
                            continue;
                        };
                        file
                    }
                    FileDragSource::OpenedSelection(file) if !service_drag => file,
                    FileDragSource::Companion(file) if service_drag => {
                        OwnedFileSelection::from_companion(file.descriptor, file.source)
                    }
                    _ => continue,
                };
                if live.is_cancelled() {
                    continue;
                }
                Some((file, live))
            } else {
                None
            };
            match self.reserve(target, Direction::Outgoing) {
                Ok(lease) if lease.layout.version() == layout.version() => {
                    let generation = lease.generation;
                    let stop = lease.stop.clone();
                    if let Err(error) = lease
                        .control_with_selection(&resources, approach, &captured, file, arm)
                        .await
                        && stop.reason() == Some(DesktopInputEndReason::Disconnected)
                    {
                        self.report_handoff(target, handoff_issue(&error));
                    }
                    if captured.overflowed(generation) {
                        self.report_handoff(target, DesktopInputIssue::InputQueueFull);
                    }
                }
                Ok(_) => self.report_handoff(target, DesktopInputIssue::LayoutChanged),
                Err(issue) => self.report_handoff(target, issue),
            }
            captured.clear();
        }
        let mut state = self.state.lock().unwrap();
        if state.armed_drag.is_some() {
            Self::clear_drag_edge_locked(&mut state);
        }
    }

    #[cfg(any(windows, test))]
    fn receive_drop(
        self: &Arc<Self>,
        peer: VerifyingKey,
        selection: DragSelection,
        directory: PathBuf,
        cancel: Option<CancellationToken>,
    ) -> Result<tokio::sync::oneshot::Receiver<Result<(), String>>, ClientError> {
        let runtime = self
            .state
            .lock()
            .unwrap()
            .runtime
            .upgrade()
            .ok_or("node closed")?;
        let binding = runtime
            .files
            .bind_destination(&peer.to_string(), &selection, directory)?;
        self.receive_bound_drop(peer, selection, runtime, binding, cancel)
    }

    #[cfg(any(windows, test))]
    fn receive_companion_drop(
        self: &Arc<Self>,
        peer: VerifyingKey,
        selection: DragSelection,
        storage: Arc<dyn DropDestinationStorage>,
        cancel: CancellationToken,
    ) -> Result<tokio::sync::oneshot::Receiver<Result<(), String>>, ClientError> {
        let runtime = self
            .state
            .lock()
            .unwrap()
            .runtime
            .upgrade()
            .ok_or("node closed")?;
        let binding =
            runtime
                .files
                .bind_companion_destination(&peer.to_string(), &selection, storage)?;
        self.receive_bound_drop(peer, selection, runtime, binding, Some(cancel))
    }

    #[cfg(any(windows, test))]
    fn receive_bound_drop(
        self: &Arc<Self>,
        peer: VerifyingKey,
        selection: DragSelection,
        runtime: Arc<crate::native_client::NativeClientRuntime>,
        binding: DestinationBinding,
        cancel: Option<CancellationToken>,
    ) -> Result<tokio::sync::oneshot::Receiver<Result<(), String>>, ClientError> {
        if cancel.as_ref().is_some_and(CancellationToken::is_cancelled) {
            return Err("file receive cancelled before admission".into());
        }
        let resources = runtime.resources.clone();
        let owner = Arc::downgrade(self);
        {
            let mut state = self.state.lock().unwrap();
            state.drops_in_progress += 1;
            state.drop_error = None;
        }
        let (done, result) = tokio::sync::oneshot::channel();
        let files = runtime.files.clone();
        runtime.files.track_job(tokio::spawn(async move {
            let job = async {
                let id = selection.id().to_owned();
                let response = match drop_request(
                    &resources,
                    peer,
                    Request::TakeDroppedFile { id: id.clone() },
                )
                .await
                {
                    Ok(reply) => reply,
                    // The member stream can end after the source committed.
                    // Keep the selected directory bound while Files resumes.
                    // Querying its original result cannot start another copy.
                    Err(_) => {
                        drop_request(&resources, peer, Request::DroppedFileResult { id }).await?
                    }
                };
                match response {
                    Reply::DropFinished(outcome) => {
                        outcome?;
                        Ok::<_, ClientError>(())
                    }
                    _ => Err("file drop refused".into()),
                }
            };
            // No request deadline after admission. Only explicit cancellation
            // or loss of the destination binding can interrupt this wait.
            let (outcome, cancelled) = tokio::select! {
                biased;
                _ = cancelled_if_present(&cancel) => (Err("file receive cancelled".into()), true),
                _ = binding.cancelled() => (Err("file receive cancelled".into()), true),
                result = job => (result.map_err(|error| error.to_string()), false),
            };
            drop(binding);
            if cancelled {
                let provider = peer.to_string();
                for item in &selection.items {
                    if files
                        .tasks
                        .status_for(&item.id)
                        .is_some_and(|task| task.direction == "receive" && task.peer == provider)
                    {
                        let _ = files.cancel(&item.id);
                    }
                }
            }
            if let Some(owner) = owner.upgrade() {
                let mut state = owner.state.lock().unwrap();
                state.drops_in_progress -= 1;
                if outcome.is_err() {
                    state.drop_error = Some("File drop failed".into());
                }
            }
            let _ = done.send(outcome);
        }));
        Ok(result)
    }

    pub(crate) async fn receive(
        self: &Arc<Self>,
        transport: ServiceTransport,
        datagrams: &tokio::sync::broadcast::Sender<bytes::Bytes>,
    ) -> Result<(), ClientError> {
        if !transport.is_member() {
            return Err("desktop input requires a member stream".into());
        }
        let peer = VerifyingKey::from_bytes(transport.remote_id().as_bytes())?;
        let mut stream = transport.stream(false).await?;
        let request = tokio::time::timeout(Duration::from_secs(4), stream.read_control()).await??;
        let response = match request {
            Request::TakeDroppedFile { id } => {
                let completion = {
                    let mut state = self.state.lock().unwrap();
                    if state
                        .released
                        .get(&id)
                        .is_some_and(|file| file.peer == peer && file.held_or_recent())
                        && let Some(runtime) = state.runtime.upgrade()
                    {
                        let group = crate::native_client::allocate_service_handle(
                            &runtime.service_handles,
                        )?;
                        let address = member_address(peer)?;
                        let source = state.released.remove(&id).expect("matched release");
                        // Register before unlocking: a result query after the take
                        // must see the Files group even if this stream is lost.
                        Some(runtime.files.submit_drop(
                            runtime.resources.clone(),
                            address,
                            group,
                            source.files,
                        ))
                    } else {
                        None
                    }
                };
                match completion {
                    Some(Ok(done)) => Reply::DropFinished(done.wait().await),
                    Some(Err(error)) => Reply::DropFinished(Err(error)),
                    None => Reply::Rejected,
                }
            }
            Request::DiscardDroppedFile { id } => {
                let mut state = self.state.lock().unwrap();
                if state
                    .released
                    .get(&id)
                    .is_some_and(|source| source.peer == peer)
                {
                    state.released.remove(&id);
                }
                Reply::Rejected
            }
            Request::HoldDroppedFile { id } => {
                let holder = Arc::new(());
                {
                    let mut state = self.state.lock().unwrap();
                    let selection = state
                        .released
                        .get_mut(&id)
                        .filter(|file| {
                            file.peer == peer
                                && file.holder.strong_count() == 0
                                && file.held_or_recent()
                        })
                        .ok_or("drop unavailable")?;
                    selection.holder = Arc::downgrade(&holder);
                }
                stream.write_control(&Reply::Holding).await?;
                // EOF or peer loss releases this ownership. A successful Take
                // moves the selection into Files independently of this stream.
                let (_, mut reader) = stream.split();
                tokio::select! {
                    _ = self.stop.cancelled() => {},
                    _ = reader.read_chunk_without_timeout() => {},
                }
                drop(holder);
                return Ok(());
            }
            Request::DroppedFileResult { id } => {
                let completion = self
                    .state
                    .lock()
                    .unwrap()
                    .runtime
                    .upgrade()
                    .and_then(|runtime| runtime.files.drop_completion(&peer.to_string(), &id));
                match completion {
                    Some(done) => Reply::DropFinished(done.wait().await),
                    None => Reply::Rejected,
                }
            }
            Request::Standby { layout, quiet } => match self.register_inbound_standby(peer, layout)
            {
                Ok(standby) => {
                    let exchange = async {
                        let (reply, interval) = if quiet {
                            let (host, _) = self.host_and_access()?;
                            let monitors = host.monitor_snapshot().to_vec();
                            let refresh_hz = host.monitor_refresh_hz_snapshot();
                            (
                                Reply::QuietStandby {
                                    monitors,
                                    refresh_hz,
                                },
                                QUIET_STANDBY_INTERVAL,
                            )
                        } else {
                            (Reply::Standby, STANDBY_INTERVAL)
                        };
                        tokio::time::timeout(WRITE_BUDGET, stream.write_control(&reply)).await??;
                        loop {
                            let ping = tokio::time::timeout(
                                interval + FOCUS_TIMEOUT,
                                stream.read_control::<()>(),
                            )
                            .await;
                            if !matches!(ping, Ok(Ok(())))
                                || !Self::accepts_standby(&self.state.lock().unwrap(), peer, layout)
                            {
                                break;
                            }
                            tokio::time::timeout(WRITE_BUDGET, stream.write_control(&())).await??;
                        }
                        stream.finish()?;
                        Ok(())
                    };
                    return tokio::select! {
                        biased;
                        _ = standby.cancel.cancelled() => {
                            stream.cancel();
                            Ok(())
                        }
                        result = exchange => result,
                    };
                }
                Err(rejection) => rejection,
            },
            Request::Describe | Request::DescribeLayout => match self.host_and_access() {
                Ok((host, access)) if member_pair(&access, peer) => {
                    let monitors = host.monitors()?;
                    if matches!(request, Request::DescribeLayout) {
                        Reply::LayoutMonitors(monitors)
                    } else {
                        Reply::Monitors(monitors)
                    }
                }
                _ => Reply::Rejected,
            },
            Request::DescribeLayoutRevision => {
                let state = self.state.lock().unwrap();
                if state.host.is_some()
                    && state
                        .access
                        .as_ref()
                        .is_some_and(|access| member_pair(access, peer))
                {
                    Reply::LayoutRevision(
                        state
                            .settings
                            .layout
                            .as_ref()
                            .map_or(0, |layout| layout.revision),
                    )
                } else {
                    Reply::Rejected
                }
            }
            Request::Arrange(layout) => self
                .accept_layout(peer, layout)
                .await
                .unwrap_or(Reply::Rejected),
            Request::Enter {
                gesture,
                edge,
                position,
                file,
                geometry,
            } => {
                let inbox = geometry
                    .as_ref()
                    .is_some_and(|entry| entry.motion_datagrams)
                    .then(|| datagrams.subscribe());
                let selection = file.map(|file| DragSelection { items: vec![file] });
                return self
                    .enter(
                        peer,
                        (stream, inbox),
                        gesture,
                        (edge, position),
                        geometry,
                        selection,
                    )
                    .await;
            }
            Request::EnterSelection {
                gesture,
                edge,
                position,
                metadata_bytes,
                geometry,
            } => {
                let selection = tokio::time::timeout(
                    FOCUS_TIMEOUT,
                    read_selection(&mut stream, metadata_bytes),
                )
                .await??;
                let inbox = geometry
                    .as_ref()
                    .is_some_and(|entry| entry.motion_datagrams)
                    .then(|| datagrams.subscribe());
                return self
                    .enter(
                        peer,
                        (stream, inbox),
                        gesture,
                        (edge, position),
                        geometry,
                        Some(selection),
                    )
                    .await;
            }
        };
        stream.write_control(&response).await?;
        stream.finish()?;
        Ok(())
    }

    async fn enter(
        self: &Arc<Self>,
        peer: VerifyingKey,
        (mut stream, inbox): (DataStream, Option<DatagramInbox>),
        gesture: u64,
        (edge, position): (Edge, Option<EdgePosition>),
        geometry: Option<EntryGeometry>,
        selection: Option<DragSelection>,
    ) -> Result<(), ClientError> {
        if selection
            .as_ref()
            .is_some_and(|selection| !selection.valid())
        {
            return Err("invalid dragged selection".into());
        }
        let incoming = (|| {
            use DesktopInputIssue::*;
            let mut lease = self.reserve(peer, Direction::Incoming)?;
            #[cfg(any(windows, test))]
            if selection.is_some() && lease.drag_host.is_none() {
                return Err(Unavailable);
            }
            #[cfg(all(target_os = "linux", not(test)))]
            if selection.is_some() {
                return Err(Unavailable);
            }
            let monitors = lease.host.monitors().map_err(|_| Unavailable)?;
            if let Some(geometry) = &geometry {
                let approach = &geometry.approach;
                if geometry.layout != lease.layout.version()
                    || (approach.desktop != peer && selection.is_some())
                {
                    return Err(LayoutChanged);
                }
                let arrangement = approach
                    .project(&lease.layout.arrangement, lease.local, monitors)
                    .ok_or(NoSharedEdge)?;
                let crossing = approach.crossing(&arrangement).ok_or(NoSharedEdge)?;
                if crossing.edge != edge {
                    return Err(NoSharedEdge);
                }
                lease.arrangement = arrangement;
                self.remember_display(approach.desktop, &approach.monitors);
                let landing = lease
                    .arrangement
                    .landing(lease.local, approach.desktop, edge, crossing.position)
                    .ok_or(NoSharedEdge)?;
                Ok((lease, landing))
            } else {
                let local = lease
                    .arrangement
                    .desktop(lease.local)
                    .ok_or(LayoutChanged)?;
                if local.monitors != monitors {
                    return Err(DisplayChanged);
                }
                let landing = lease
                    .arrangement
                    .landing(lease.local, peer, edge, position.ok_or(NoSharedEdge)?)
                    .ok_or(NoSharedEdge)?;
                Ok((lease, landing))
            }
        })();
        let issue = match incoming {
            Ok((lease, landing)) => {
                let stop = lease.stop.clone();
                let result = lease
                    .receive(
                        (stream, inbox),
                        gesture,
                        landing,
                        geometry.map(|entry| entry.approach),
                        selection,
                    )
                    .await;
                if let Err(error) = &result
                    && stop.reason() == Some(DesktopInputEndReason::Disconnected)
                {
                    self.report_handoff(peer, handoff_issue(error));
                }
                return result;
            }
            Err(issue) => issue,
        };
        self.report_handoff(peer, issue);
        let reply = if geometry.is_some() {
            Reply::Declined(issue)
        } else {
            Reply::Rejected
        };
        stream.write_control(&reply).await?;
        stream.finish()?;
        Ok(())
    }
}

fn handoff_issue(error: &ClientError) -> DesktopInputIssue {
    error
        .downcast_ref::<DesktopInputIssue>()
        .copied()
        .unwrap_or(DesktopInputIssue::Transport)
}

// Multi-item metadata uses bounded stream records; filenames and sizes are
// allowed during hover, file contents and destination paths are not.
pub(crate) const SELECTION_METADATA_LIMIT: usize = 1024 * 1024;

// Required JSON fields with one-digit size/count and no escaping. A file's
// null tree count, longer numbers and escaped names can only use more space.
#[cfg(any(windows, test))]
pub(crate) fn drag_root_minimum(name: &str) -> usize {
    br#"{"id":"","name":"","size":0,"tree_entries":0}"#.len() + 32 + name.len()
}

#[cfg(any(windows, test))]
pub(crate) fn drag_metadata_budget(paths: &[PathBuf]) -> io::Result<usize> {
    let count = paths.len();
    let remaining = SELECTION_METADATA_LIMIT
        .checked_sub(br#"{"items":[]}"#.len() + count.saturating_sub(1))
        .filter(|_| count != 0)
        .ok_or(io::ErrorKind::InvalidInput)?;
    paths.iter().try_fold(remaining, |remaining, path| {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or(io::ErrorKind::InvalidInput)?;
        remaining
            .checked_sub(drag_root_minimum(name))
            .ok_or_else(|| io::ErrorKind::InvalidInput.into())
    })
}

#[cfg(any(windows, test))]
async fn drop_request(
    resources: &ResourceEndpoint,
    peer: VerifyingKey,
    request: Request,
) -> Result<Reply, ClientError> {
    let mut stream = connect(resources, peer).await?;
    stream.write_control(&request).await?;
    stream.finish()?;
    let (_, mut recv) = stream.split();
    let bytes = recv
        .read_chunk_without_timeout()
        .await?
        .ok_or("drop result missing")?;
    Ok(serde_json::from_slice(&bytes)?)
}

async fn read_selection(
    stream: &mut DataStream,
    size: usize,
) -> Result<DragSelection, ClientError> {
    if size == 0 || size > SELECTION_METADATA_LIMIT {
        return Err("invalid drag metadata size".into());
    }
    let mut bytes = Vec::new();
    while bytes.len() < size {
        let chunk = stream.read_chunk().await?;
        if chunk.is_empty() || chunk.len() > size - bytes.len() {
            return Err("invalid drag metadata record".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(serde_json::from_slice(&bytes)?)
}

#[cfg(any(windows, target_os = "linux", test))]
async fn write_entry(
    stream: &mut DataStream,
    gesture: u64,
    edge: Edge,
    position: Option<EdgePosition>,
    geometry: Option<EntryGeometry>,
    selection: Option<&DragSelection>,
) -> Result<(), ClientError> {
    let single =
        selection
            .filter(|_| geometry.is_none())
            .and_then(|files| match files.items.as_slice() {
                [item] if item.tree_entries.is_none() => Some(item.clone()),
                _ => None,
            });
    if let Some(selection) = selection
        && single.is_none()
    {
        let mut bytes = serde_json::to_vec(selection)?;
        if bytes.len() > SELECTION_METADATA_LIMIT {
            let mut basic = selection.clone();
            for item in &mut basic.items {
                item.preview = None;
            }
            bytes = serde_json::to_vec(&basic)?;
        }
        if bytes.len() > SELECTION_METADATA_LIMIT {
            return Err("drag selection metadata too large".into());
        }
        stream
            .write_control(&Request::EnterSelection {
                gesture,
                edge,
                position,
                metadata_bytes: bytes.len(),
                geometry,
            })
            .await?;
        for chunk in bytes.chunks(crate::data_stream::CHUNK_BYTES) {
            stream.write_chunk(chunk).await?;
        }
    } else {
        stream
            .write_control(&Request::Enter {
                gesture,
                edge,
                position,
                file: single,
                geometry,
            })
            .await?;
    }
    Ok(())
}

pub(crate) fn member_pair(access: &ServiceAccess, peer: VerifyingKey) -> bool {
    peer != access.local && access.member(access.local) && access.member(peer)
}

fn permitted(access: &ServiceAccess, peer: VerifyingKey, direction: Direction) -> bool {
    member_pair(access, peer)
        && match direction {
            Direction::Incoming => access.permits_service(SERVICE, peer),
            Direction::Outgoing => {
                desktop_declared(access, peer)
                    && access
                        .ledger
                        .allows(peer, SERVICE, access.local, &access.auth, now())
            }
        }
}

#[cfg(any(windows, test))]
fn drag_files_permitted(access: &ServiceAccess, peer: VerifyingKey, direction: Direction) -> bool {
    let (provider, allowed) = match direction {
        Direction::Outgoing => (peer, access.can_send(peer)),
        Direction::Incoming => (access.local, access.can_receive(peer)),
    };
    allowed
        && access
            .ledger
            .declaration(provider, Service::Files)
            .is_none_or(|declaration| {
                declaration.enabled
                    && declaration.capable
                    && access.declaration_is_current(&declaration)
            })
}

fn desktop_declared(access: &ServiceAccess, provider: VerifyingKey) -> bool {
    access
        .ledger
        .declaration(provider, SERVICE)
        .is_some_and(|declaration| {
            declaration.capable
                && declaration.enabled
                && access.declaration_is_current(&declaration)
        })
}

async fn connect(
    resources: &ResourceEndpoint,
    peer: VerifyingKey,
) -> Result<DataStream, ClientError> {
    Ok(connect_transport(resources, peer)
        .await?
        .stream(true)
        .await?)
}

async fn connect_transport(
    resources: &ResourceEndpoint,
    peer: VerifyingKey,
) -> Result<ServiceTransport, ClientError> {
    let address = member_address(peer)?;
    let transport = resources
        .connect_service(address, MemberService::DesktopInput)
        .await?;
    if !transport.is_member() {
        return Err("desktop input requires a member stream".into());
    }
    Ok(transport)
}

fn member_address(peer: VerifyingKey) -> Result<EndpointAddr, ClientError> {
    Ok(EndpointAddr::new(iroh::EndpointId::from_bytes(
        peer.as_bytes(),
    )?))
}

fn neighbours<'a>(
    layout: &'a Arrangement,
    approach: &'a Approach,
) -> impl Iterator<Item = VerifyingKey> + 'a {
    layout.placements().iter().filter_map(move |placement| {
        (placement.node != approach.desktop
            && layout.shares_side(approach.desktop, placement.node, approach.edge))
        .then_some(placement.node)
    })
}

async fn read_layout_revision(
    resources: &ResourceEndpoint,
    peer: VerifyingKey,
) -> Result<u64, ClientError> {
    let mut stream = connect(resources, peer).await?;
    stream
        .write_control(&Request::DescribeLayoutRevision)
        .await?;
    match stream.read_control().await? {
        Reply::LayoutRevision(revision) => Ok(revision),
        _ => Err(DesktopInputIssue::Unavailable.into()),
    }
}

async fn describe_display(
    resources: &ResourceEndpoint,
    peer: VerifyingKey,
    modern: bool,
    existing: bool,
) -> Result<Vec<Rect>, ClientError> {
    let mut stream = if existing {
        let address = member_address(peer)?;
        let (owner, gate) = resources
            .member_fusion
            .as_ref()
            .ok_or("no member connection owner")?;
        if !gate.member_contact_allowed(address.id) {
            return Err(DesktopInputIssue::PermissionDenied.into());
        }
        let connection = owner
            .reuse_until(address.id, tokio::time::Instant::now() + FOCUS_TIMEOUT)
            .await?
            .ok_or("member offline")?;
        if !gate.member_contact_allowed(address.id) {
            return Err(DesktopInputIssue::PermissionDenied.into());
        }
        ServiceContact::Member(connection)
            .open(MemberService::DesktopInput)
            .await?
            .stream(true)
            .await?
    } else {
        connect(resources, peer).await?
    };
    stream
        .write_control(&if modern {
            Request::DescribeLayout
        } else {
            Request::Describe
        })
        .await?;
    let reply: Reply = stream.read_control().await?;
    match reply {
        Reply::Monitors(monitors) if !modern && valid_monitors(&monitors) => Ok(monitors),
        Reply::LayoutMonitors(monitors) if modern && valid_monitors(&monitors) => Ok(monitors),
        _ => Err(DesktopInputIssue::Unavailable.into()),
    }
}

#[cfg(any(windows, target_os = "linux", test))]
async fn select_neighbour(
    resources: &ResourceEndpoint,
    owner: &NativeDesktopInput,
    layout: &Arrangement,
    approach: &Approach,
) -> Result<Option<VerifyingKey>, (VerifyingKey, DesktopInputIssue)> {
    let candidates: Vec<_> = {
        let state = owner.state.lock().unwrap();
        neighbours(layout, approach)
            .filter(|peer| !state.stream_viewers.contains_key(peer))
            .collect()
    };
    if candidates.len() < 2 {
        return Ok(candidates.first().copied());
    }
    let displays = futures_util::future::join_all(candidates.iter().map(|&peer| async move {
        let current = tokio::time::timeout(
            FOCUS_TIMEOUT,
            describe_display(resources, peer, false, true),
        )
        .await
        .ok()
        .and_then(Result::ok);
        let monitors = current.or_else(|| layout.desktop(peer).map(|p| p.monitors.clone()));
        (peer, monitors)
    }))
    .await;
    let state = owner.state.lock().unwrap();
    let mut covering = displays
        .into_iter()
        .filter(|(peer, _)| !state.stream_viewers.contains_key(peer))
        .filter_map(|(peer, monitors)| approach.project(layout, peer, monitors?).map(|_| peer));
    let first = covering.next();
    if let Some(second) = covering.next() {
        return Err((second, DesktopInputIssue::AmbiguousEdge));
    }
    Ok(first)
}

#[cfg(any(windows, target_os = "linux", test))]
struct PreparedFocus {
    send: DataWriter,
    recv: DataReader,
    focus: u64,
    arrangement: Arrangement,
    modern: bool,
    #[cfg(any(windows, test))]
    datagrams: Option<ServiceDatagramSender>,
}

#[cfg(any(windows, target_os = "linux", test))]
async fn prepare_focus(
    resources: &ResourceEndpoint,
    peer: VerifyingKey,
    gesture: u64,
    layout: &SavedLayout,
    approach: Approach,
    selection: Option<&DragSelection>,
    cancel: &CancellationToken,
) -> Result<PreparedFocus, ClientError> {
    use DesktopInputIssue::*;
    let legacy = layout
        .arrangement
        .desktop(approach.desktop)
        .filter(|p| p.monitors == approach.monitors)
        .and_then(|_| approach.crossing(&layout.arrangement))
        .filter(|crossing| crossing.target == peer);
    let edge = approach.edge.opposite();
    let transport = connect_transport(resources, peer).await?;
    #[cfg(any(windows, test))]
    let datagrams = transport.datagrams(DATAGRAM_BYTES);
    #[cfg(all(target_os = "linux", not(test)))]
    let datagrams: Option<ServiceDatagramSender> = None;
    let mut stream = transport.stream(true).await?;
    let exchange = async {
        write_entry(
            &mut stream,
            gesture,
            edge,
            legacy.map(|crossing| crossing.position),
            Some(EntryGeometry {
                layout: layout.version(),
                approach: approach.clone(),
                motion_datagrams: datagrams.is_some(),
            }),
            selection,
        )
        .await?;
        match stream.read_control().await? {
            Reply::Accepted {
                gesture: confirmed,
                focus,
                monitors,
                motion_datagrams,
                prepared,
            } if confirmed == gesture => {
                Ok::<_, ClientError>((focus, monitors, motion_datagrams, prepared))
            }
            Reply::Declined(issue) => Err(issue.into()),
            _ => Err(Unavailable.into()),
        }
    };
    let (focus, monitors, motion_datagrams, prepared) =
        tokio::time::timeout(FOCUS_TIMEOUT, exchange).await??;
    #[cfg(all(target_os = "linux", not(test)))]
    if motion_datagrams {
        return Err("peer accepted unoffered motion datagrams".into());
    }
    let modern = monitors.is_some();
    let arrangement = match monitors {
        Some(monitors) => approach
            .project(&layout.arrangement, peer, monitors)
            .ok_or(NoSharedEdge)?,
        None if legacy.is_some() => layout.arrangement.clone(),
        None => return Err(DisplayChanged.into()),
    };
    let (mut send, mut recv) = stream.split();
    if !prepared || !modern || selection.is_some() {
        write(&mut send, &Event::Begin { focus }, cancel).await?;
        if !matches!(
            tokio::time::timeout(FOCUS_TIMEOUT, read(&mut recv)).await??,
            Event::Ready { focus: ready } if ready == focus
        ) {
            return Err(Unavailable.into());
        }
    }
    Ok(PreparedFocus {
        send,
        recv,
        focus,
        arrangement,
        modern,
        #[cfg(any(windows, test))]
        datagrams: datagrams.filter(|_| motion_datagrams),
    })
}

#[cfg(any(windows, target_os = "linux", test))]
struct NextFocus {
    peer: VerifyingKey,
    arrangement: Arrangement,
    pending: Option<PreparedFocus>,
}

#[cfg(any(windows, target_os = "linux", test))]
async fn prepare_next_focus(
    resources: &ResourceEndpoint,
    owner: &NativeDesktopInput,
    gesture: u64,
    layout: SavedLayout,
    approach: Approach,
    cancel: CancellationToken,
) -> Result<Option<NextFocus>, (VerifyingKey, DesktopInputIssue)> {
    use DesktopInputIssue::*;
    let Some(peer) = select_neighbour(resources, owner, &layout.arrangement, &approach).await?
    else {
        return Ok(None);
    };
    let (host, access) = owner.host_and_access().map_err(|_| (peer, Unavailable))?;
    let local = access.local;
    if peer == local {
        let monitors = host.monitors().map_err(|_| (peer, Unavailable))?;
        let arrangement = approach
            .project(&layout.arrangement, local, monitors)
            .ok_or((peer, NoSharedEdge))?;
        return Ok(Some(NextFocus {
            peer,
            arrangement,
            pending: None,
        }));
    }
    if !permitted(&access, peer, Direction::Outgoing) {
        return Err((peer, PermissionDenied));
    }
    let pending = tokio::time::timeout(
        FOCUS_TIMEOUT,
        prepare_focus(resources, peer, gesture, &layout, approach, None, &cancel),
    )
    .await
    .map_err(|_| (peer, Transport))?
    .map_err(|error| (peer, handoff_issue(&error)))?;
    if !pending.modern {
        return Err((peer, LayoutChanged));
    }
    Ok(Some(NextFocus {
        peer,
        arrangement: pending.arrangement.clone(),
        pending: Some(pending),
    }))
}

#[cfg(any(windows, target_os = "linux", test))]
async fn ask_yield(
    send: &mut DataWriter,
    recv: &mut DataReader,
    focus: u64,
    target: VerifyingKey,
    edge: Edge,
    monitors: Vec<Rect>,
    cancel: &CancellationToken,
) -> Result<Option<Point>, ClientError> {
    write(
        send,
        &Event::Yield {
            focus,
            target,
            edge,
            monitors,
        },
        cancel,
    )
    .await?;
    let response = async {
        loop {
            match read(recv).await? {
                Event::Released {
                    focus: released,
                    point,
                } if released == focus => return Ok(point),
                Event::Boundary { .. } | Event::Grant { .. } => {}
                _ => return Err(DesktopInputIssue::Unavailable.into()),
            }
        }
    };
    tokio::select! {
        _ = cancel.cancelled() => Err(DesktopInputIssue::Unavailable.into()),
        reply = tokio::time::timeout(FOCUS_TIMEOUT, response) => reply?,
    }
}

struct Lease {
    owner: Arc<NativeDesktopInput>,
    host: Arc<dyn DesktopHost>,
    #[cfg(any(windows, test))]
    drag_host: Option<Arc<dyn DesktopDragHost>>,
    generation: u64,
    local: VerifyingKey,
    peer: VerifyingKey,
    stop: FocusStop,
    layout: SavedLayout,
    arrangement: Arrangement,
}

impl Lease {
    #[cfg(any(windows, test))]
    fn begin_drag(
        &self,
        arm: Option<&CancellationToken>,
    ) -> Result<CancellationToken, ClientError> {
        let mut state = self.owner.state.lock().unwrap();
        let focus = state
            .focus
            .as_ref()
            .filter(|focus| focus.generation == self.generation && !self.stop.token.is_cancelled())
            .ok_or(DesktopInputIssue::Unavailable)?;
        if let Some(drag) = state.drag.as_ref().filter(|drag| drag.owns(focus)) {
            return Ok(drag.cancel.clone());
        }
        if arm.is_some_and(CancellationToken::is_cancelled) {
            return Err(DesktopInputIssue::Unavailable.into());
        }
        let drag = DragGesture {
            generation: self.generation,
            peer: self.peer,
            direction: focus.direction,
            cancel: CancellationToken::new(),
            release_latched: false,
        };
        if !state
            .access
            .as_ref()
            .is_some_and(|access| drag.permitted(access))
        {
            return Err(DesktopInputIssue::PermissionDenied.into());
        }
        let cancel = drag.cancel.clone();
        state.drag = Some(drag);
        Ok(cancel)
    }

    #[cfg(any(windows, test))]
    fn finish_drag(&self, release_latched: bool) {
        let mut state = self.owner.state.lock().unwrap();
        if state
            .drag
            .as_ref()
            .is_some_and(|drag| drag.generation == self.generation)
        {
            if release_latched {
                state.drag.as_mut().unwrap().release_latched = true;
            } else {
                state.drag = None;
            }
        }
    }

    fn establish(&self, at: Option<Point>, drag: bool) -> Result<(), ClientError> {
        let mut state = self.owner.state.lock().unwrap();
        if self.stop.token.is_cancelled() || !self.host.interactive() {
            return Err(DesktopInputIssue::Unavailable.into());
        }
        if let Some(at) = at {
            if !self.host.receive_route(self.generation, self.stop.clone()) {
                return Err(DesktopInputIssue::Busy.into());
            }
            self.host.place(at)?;
        } else {
            #[cfg(any(windows, target_os = "linux", test))]
            if !self.host.route(self.generation, self.stop.clone(), drag) {
                return Err(DesktopInputIssue::Busy.into());
            }
        }
        let focus = state.focus.as_mut().expect("focus owned by lease");
        focus.established = true;
        focus.dragging = drag;
        state.handoff_issue = None;
        Ok(())
    }

    #[cfg(test)]
    async fn control(
        self,
        resources: &ResourceEndpoint,
        approach: Approach,
        captured: &CaptureQueue,
        file: Option<(OwnedFileSelection, CancellationToken)>,
    ) -> Result<(), ClientError> {
        self.control_with_selection(resources, approach, captured, file, None)
            .await
    }

    #[cfg(any(windows, target_os = "linux", test))]
    async fn control_with_selection(
        mut self,
        resources: &ResourceEndpoint,
        mut approach: Approach,
        captured: &CaptureQueue,
        file: Option<(OwnedFileSelection, CancellationToken)>,
        arm: Option<CancellationToken>,
    ) -> Result<(), ClientError> {
        #[cfg(any(windows, test))]
        let mut file = file;
        #[cfg(any(windows, test))]
        if file.is_some() {
            self.begin_drag(arm.as_ref())?;
        }
        #[cfg(all(target_os = "linux", not(test)))]
        let descriptor: Option<DragSelection> = None;
        #[cfg(any(windows, test))]
        let descriptor = file
            .as_ref()
            .map(|(file, _)| file.drag_descriptor())
            .transpose()?;
        let Some(point) = self.current_edge(&approach, file.is_some())? else {
            return Ok(());
        };
        approach.point = point;
        let prepared = {
            let prepare = tokio::time::timeout(
                FOCUS_TIMEOUT,
                prepare_focus(
                    resources,
                    self.peer,
                    self.generation,
                    &self.layout,
                    approach.clone(),
                    descriptor.as_ref(),
                    &self.stop.token,
                ),
            );
            tokio::pin!(prepare);
            let mut check_edge = tokio::time::interval(GRANT_INTERVAL);
            check_edge.tick().await;
            loop {
                tokio::select! {
                    biased;
                    _ = self.stop.token.cancelled() => return Ok(()),
                    _ = cancelled_if_present(&arm) => return Ok(()),
                    _ = check_edge.tick() => {
                        if self.current_edge(&approach, file.is_some())?.is_none()
                            || file.as_ref().is_some_and(|(_, live)| live.is_cancelled())
                        {
                            return Ok(());
                        }
                    }
                    ready = &mut prepare => break ready??,
                }
            }
        };
        let PreparedFocus {
            mut send,
            mut recv,
            mut focus,
            arrangement,
            modern,
            #[cfg(any(windows, test))]
            datagrams,
            ..
        } = prepared;
        let Some(point) = self.current_edge(&approach, file.is_some())? else {
            return Ok(());
        };
        approach.point = point;
        if !approach
            .crossing(&arrangement)
            .is_some_and(|crossing| crossing.target == self.peer)
        {
            return Ok(());
        }
        captured.clear();
        if arm.as_ref().is_some_and(CancellationToken::is_cancelled)
            || file.as_ref().is_some_and(|(_, live)| live.is_cancelled())
        {
            return Ok(());
        }
        self.establish(None, file.is_some())?;
        if modern {
            write(&mut send, &Event::Commit { focus, point }, &self.stop.token).await?;
            if let Some(display) = arrangement.desktop(self.peer) {
                self.owner.remember_display(self.peer, &display.monitors);
            }
        }
        self.arrangement = arrangement;
        #[cfg(any(windows, test))]
        let mut motion = MotionTx::new(datagrams);
        // Linux negotiates the ordered stream only; sequence resets with each focus.
        #[cfg(all(target_os = "linux", not(test)))]
        let mut sequence = 1u64;
        let mut paused = false;
        let mut snapshot_at = None;
        let mut grant = 0;
        let mut confirmed = Instant::now();
        let watchdog = tokio::time::sleep_until((confirmed + FOCUS_TIMEOUT).into());
        tokio::pin!(watchdog);
        let mut report =
            tokio::time::interval_at(tokio::time::Instant::now() + perf::INTERVAL, perf::INTERVAL);
        report.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut boundary: Option<Approach> = None;
        let owner = self.owner.clone();
        let host = self.host.clone();
        let start_switch = |edge: Approach| -> futures_util::future::BoxFuture<'_, _> {
            Box::pin(prepare_next_focus(
                resources,
                &owner,
                self.generation,
                self.layout.clone(),
                edge,
                self.stop.token.clone(),
            ))
        };
        let mut switching = None;
        let mut requested = None;
        let can_switch = modern && self.layout.arrangement.placements().len() > 2 && file.is_none();
        loop {
            #[cfg(any(windows, test))]
            let checkpoint = motion.checkpoint_at.filter(|_| !paused);
            #[cfg(all(target_os = "linux", not(test)))]
            let checkpoint: Option<tokio::time::Instant> = None;
            let next = tokio::select! {
                biased;
                _ = self.stop.token.cancelled() => break,
                _ = &mut watchdog => {
                    self.stop.end(DesktopInputEndReason::AckTimeout);
                    break;
                },
                _ = report.tick() => {
                    #[cfg(any(windows, test))]
                    motion.tick();
                    continue;
                },
                _ = async { tokio::time::sleep_until(checkpoint.unwrap()).await }, if checkpoint.is_some() => {
                    #[cfg(any(windows, test))]
                    if confirmed.elapsed() < INPUT_FRESHNESS {
                        motion.flush_fence(&mut send, (focus, grant), &self.stop.token).await?;
                    } else {
                        paused = true;
                    }
                    continue;
                },
                event = read(&mut recv) => {
                    let event = event?;
                    if let Event::Aborted { focus: aborted, issue, motion_blocked } = event
                        && aborted == focus
                    {
                        if motion_blocked && issue == DesktopInputIssue::PermissionDenied {
                            self.stop.end(DesktopInputEndReason::MotionBlocked);
                            self.finish();
                            send.finish()?;
                            return Ok(());
                        }
                        return Err(issue.into());
                    }
                    if let Event::Grant { focus: target, grant: next, resync } = event
                        && target == focus && next > grant
                    {
                        let reply = if resync || paused || confirmed.elapsed() >= INPUT_FRESHNESS {
                            let (at, mut held) = self.host.held_input();
                            snapshot_at = Some(at);
                            held.dragging &= file.is_some();
                            #[cfg(any(windows, test))]
                            if !held.dragging && file.take().is_some() {
                                self.owner.clear_drag_edge();
                                self.set_dragging(false);
                                self.finish_drag(false);
                            }
                            #[cfg(any(windows, test))]
                            if !paused { motion.perf.paused_count += 1; }
                            paused = false;
                            #[cfg(any(windows, test))]
                            let (sequence, motion_epoch) = (motion.sequence, motion.resume());
                            #[cfg(all(target_os = "linux", not(test)))]
                            let motion_epoch = None;
                            Event::Resume { focus, grant: next, sequence, held, motion_epoch }
                        } else {
                            Event::Ack { focus, grant: next }
                        };
                        #[cfg(all(target_os = "linux", not(test)))]
                        write(&mut send, &reply, &self.stop.token).await?;
                        #[cfg(any(windows, test))]
                        motion.write(&mut send, &reply, &self.stop.token).await?;
                        confirmed = Instant::now();
                        watchdog.as_mut().reset((confirmed + FOCUS_TIMEOUT).into());
                        grant = next;
                        continue;
                    }
                    if let Event::Boundary { focus: offered, ref approach } = event
                        && can_switch && offered == focus
                    {
                        let approach = approach.clone().filter(|edge| {
                            edge.desktop == self.peer && valid_monitors(&edge.monitors)
                        });
                        if boundary.as_ref().map(|at| at.edge) != approach.as_ref().map(|at| at.edge) {
                            switching = None;
                        }
                        if switching.is_none() && let Some(edge) = &approach {
                            requested = Some(edge.clone());
                            switching = Some(start_switch(edge.clone()));
                        }
                        boundary = approach;
                        continue;
                    }
                    if let Event::Edge { focus: returning, edge, position } = event
                        && returning == focus
                        && let Some(at) = self.arrangement.landing(self.local, self.peer, edge, position)
                    {
                        self.place_local(at)?;
                        self.stop.end(DesktopInputEndReason::Returned);
                    } else if matches!(event, Event::Leave { focus: leaving } if leaving == focus) {
                        self.stop.end(DesktopInputEndReason::PeerReleased);
                    } else {
                        return Err("invalid desktop focus response".into());
                    }
                    break;
                }
                prepared = async { switching.as_mut().expect("pending desktop handoff").await }, if switching.is_some() => {
                    switching = None;
                    let Some(at) = &mut boundary else { continue };
                    let next = match prepared {
                        Ok(Some(next)) if at.crossing(&next.arrangement)
                            .is_some_and(|crossing| crossing.target == next.peer) => next,
                        result => {
                            if requested.as_ref() != Some(at) {
                                requested = Some(at.clone());
                                switching = Some(start_switch(at.clone()));
                            } else if let Err((peer, issue)) = result {
                                owner.report_handoff(peer, issue);
                            }
                            continue;
                        }
                    };
                    let (_, held) = host.held_input();
                    if !held.keys.is_empty() || !held.buttons.is_empty() {
                        continue;
                    }
                    let monitors = &next.arrangement.desktop(next.peer)
                        .ok_or(DesktopInputIssue::LayoutChanged)?.monitors;
                    if next.peer == self.local && host.monitors()?.as_slice() != monitors {
                        continue;
                    }
                    // Once Yield is sent, the old peer may release control. Serialize
                    // that decision with suspension of the destination until focus moves.
                    let handoff = if next.pending.is_some() {
                        let Some(handoff) = owner.begin_handoff(next.peer) else { continue };
                        Some(handoff)
                    } else {
                        None
                    };
                    #[cfg(any(windows, test))]
                    if !paused && confirmed.elapsed() < INPUT_FRESHNESS {
                        motion.flush_fence(&mut send, (focus, grant), &self.stop.token).await?;
                    }
                    let Some(point) = ask_yield(
                        &mut send, &mut recv, focus, next.peer, at.edge, monitors.clone(), &self.stop.token,
                    ).await? else { continue };
                    at.point = point;
                    let crossing = at.crossing(&next.arrangement).ok_or(DesktopInputIssue::NoSharedEdge)?;
                    if let Some(mut pending) = next.pending {
                        let (_, held) = host.held_input();
                        if !held.keys.is_empty() || !held.buttons.is_empty() {
                            return Ok(());
                        }
                        {
                            let mut state = owner.state.lock().unwrap();
                            if self.stop.token.is_cancelled()
                                || !state.access.as_ref().is_some_and(|access| {
                                    permitted(access, next.peer, Direction::Outgoing)
                                })
                            {
                                return Ok(());
                            }
                            state.focus.as_mut().expect("outgoing desktop focus").peer = next.peer;
                            state.handoff_issue = None;
                        }
                        drop(handoff);
                        self.peer = next.peer;
                        self.arrangement = next.arrangement;
                        write(&mut pending.send, &Event::Commit { focus: pending.focus, point }, &self.stop.token).await?;
                        (send, recv, focus) = (pending.send, pending.recv, pending.focus);
                        #[cfg(any(windows, test))]
                        { motion = MotionTx::new(pending.datagrams); }
                        #[cfg(all(target_os = "linux", not(test)))]
                        { sequence = 1; }
                        report.reset();
                        (paused, snapshot_at, grant, confirmed) = (false, None, 0, Instant::now());
                        watchdog.as_mut().reset((confirmed + FOCUS_TIMEOUT).into());
                        boundary = None;
                        continue;
                    }
                    let landing = next.arrangement.landing(
                        self.local, self.peer, crossing.edge, crossing.position,
                    ).ok_or(DesktopInputIssue::NoSharedEdge)?;
                    self.place_local(landing)?;
                    self.stop.end(DesktopInputEndReason::Returned);
                    break;
                }
                event = captured.recv() => event,
            };
            match next {
                Capture::Event {
                    generation,
                    captured_at,
                    input,
                } if generation == self.generation => {
                    #[cfg(any(windows, test))]
                    if matches!(input, Input::Motion(_)) {
                        motion.perf.raw_events += 1;
                    }
                    if snapshot_at.is_some_and(|at| captured_at <= at) {
                        continue;
                    }
                    if paused
                        || captured_at.elapsed() >= INPUT_FRESHNESS
                        || confirmed.elapsed() >= INPUT_FRESHNESS
                    {
                        #[cfg(any(windows, test))]
                        if !paused {
                            motion.perf.paused_count += 1;
                        }
                        paused = true;
                        continue;
                    }
                    if !owner.should_propagate_input(input, |key| {
                        host.held_input().1.keys.contains(&key)
                    }) {
                        continue;
                    }
                    #[cfg(all(target_os = "linux", not(test)))]
                    {
                        let input = match input {
                            Input::Motion(delta) => {
                                Input::Motion(captured.drain_motion(generation, delta).0)
                            }
                            input => input,
                        };
                        write(
                            &mut send,
                            &Event::Ordered {
                                focus,
                                grant,
                                sequence,
                                input,
                                motion_fence: None,
                            },
                            &self.stop.token,
                        )
                        .await?;
                        sequence = sequence
                            .checked_add(1)
                            .ok_or("desktop input sequence exhausted")?;
                    }
                    #[cfg(any(windows, test))]
                    {
                        if let Input::Motion(delta) = input {
                            let (delta, merged) = captured.drain_motion(generation, delta);
                            motion.perf.raw_events += merged;
                            motion.perf.coalesced_events += merged;
                            motion
                                .send_motion(&mut send, (focus, grant), delta, &self.stop.token)
                                .await?;
                            continue;
                        }
                        if file.is_some()
                            && matches!(
                                input,
                                Input::Key {
                                    key: PhysicalKey {
                                        page: 7,
                                        usage: 0x29
                                    },
                                    down: true,
                                }
                            )
                        {
                            self.owner.clear_drag_edge();
                            self.stop.end(DesktopInputEndReason::Escape);
                            break;
                        }
                        let released = if matches!(
                            input,
                            Input::Button {
                                button: Button::Left,
                                down: false
                            }
                        ) && let Some((file, _)) = file.take()
                            && let Some(descriptor) = &descriptor
                        {
                            self.owner.clear_drag_edge();
                            let mut state = self.owner.state.lock().unwrap();
                            if self.stop.token.is_cancelled() {
                                break;
                            }
                            state.focus.as_mut().expect("focus owned by lease").dragging = false;
                            if let Some(drag) = state.drag.take() {
                                drag.cancel.cancel();
                            }
                            let id = descriptor.id().to_owned();
                            self.owner.layout_changed.notify_one();
                            state.released.insert(
                                id.clone(),
                                ReleasedSelection {
                                    peer: self.peer,
                                    files: file,
                                    released_at: Instant::now(),
                                    holder: Default::default(),
                                },
                            );
                            Some(id)
                        } else {
                            None
                        };
                        let result = motion
                            .discrete(&mut send, (focus, grant), input, &self.stop.token)
                            .await;
                        if result.is_err()
                            && let Some(id) = released
                        {
                            let mut state = self.owner.state.lock().unwrap();
                            state.released.remove(&id);
                        }
                        result?;
                    }
                }
                _ => {}
            }
        }
        #[cfg(any(windows, test))]
        let flush = !paused
            && confirmed.elapsed() < INPUT_FRESHNESS
            && !matches!(
                self.stop.reason(),
                Some(DesktopInputEndReason::Returned | DesktopInputEndReason::PeerReleased)
            );
        self.finish();
        #[cfg(any(windows, test))]
        if flush {
            let _ = motion
                .flush_fence(&mut send, (focus, grant), &self.owner.stop)
                .await;
        }
        #[cfg(any(windows, test))]
        drop(motion);
        notify_leave(&mut send, focus).await;
        Ok(())
    }

    #[cfg(any(windows, target_os = "linux", test))]
    fn current_edge(
        &self,
        approach: &Approach,
        dragging: bool,
    ) -> Result<Option<Point>, ClientError> {
        let monitors = self.host.monitor_snapshot();
        if monitors.as_ref() != approach.monitors.as_slice() {
            return Err(DesktopInputIssue::DisplayChanged.into());
        }
        let at = self.host.cursor()?;
        if dragging {
            return Ok(monitors
                .iter()
                .find(|rect| rect.contains(approach.point))
                .and_then(|&monitor| drag_edge_point(&monitors, monitor, approach.edge, at)));
        }
        Ok(leaving_edge(&monitors, at, approach.edge.outward(2))
            .and_then(|(edge, _, _)| (edge == approach.edge).then_some(at)))
    }

    async fn receive(
        self,
        (mut stream, inbox): (DataStream, Option<DatagramInbox>),
        gesture: u64,
        landing: Point,
        mut approach: Option<Approach>,
        file: Option<DragSelection>,
    ) -> Result<(), ClientError> {
        let focus = self.generation;
        #[cfg(any(windows, test))]
        if file.is_some() && self.drag_host.is_none() {
            let reply = if approach.is_some() {
                Reply::Declined(DesktopInputIssue::Unavailable)
            } else {
                Reply::Rejected
            };
            let _ = stream.write_control(&reply).await;
            let _ = stream.finish();
            return Err(DesktopInputIssue::Unavailable.into());
        }
        #[cfg(any(windows, test))]
        let drag_cancel = if file.is_some() {
            match self.begin_drag(None) {
                Ok(cancel) => Some(cancel),
                Err(error) => {
                    let reply = if approach.is_some() {
                        Reply::Declined(handoff_issue(&error))
                    } else {
                        Reply::Rejected
                    };
                    let _ = stream.write_control(&reply).await;
                    let _ = stream.finish();
                    return Err(error);
                }
            }
        } else {
            None
        };
        let can_switch =
            approach.is_some() && file.is_none() && self.layout.arrangement.placements().len() > 2;
        let sent_accept = Instant::now();
        let monitors = &self
            .arrangement
            .desktop(self.local)
            .ok_or(DesktopInputIssue::LayoutChanged)?
            .monitors;
        stream
            .write_control(&Reply::Accepted {
                gesture,
                focus,
                monitors: approach.as_ref().map(|_| monitors.clone()),
                motion_datagrams: inbox.is_some(),
                prepared: approach.is_some() && file.is_none(),
            })
            .await?;
        let (mut send, mut recv) = stream.split();
        let first = tokio::select! {
            _ = self.stop.token.cancelled() => return Ok(()),
            received = tokio::time::timeout(FOCUS_TIMEOUT, read(&mut recv)) => received??,
        };
        // The acceptance already binds this focus to the exact monitor
        // snapshot. Legacy senders still echo Begin; OLE always requires it.
        let early_commit = match first {
            Event::Commit { focus: id, point }
                if id == focus && approach.is_some() && file.is_none() =>
            {
                Some(point)
            }
            Event::Begin { focus: id } if id == focus => None,
            _ => return Err("desktop input focus was not started".into()),
        };
        let round_trip = sent_accept.elapsed().min(FOCUS_TIMEOUT);
        let dragging = file.is_some();
        #[cfg(not(any(windows, test)))]
        if dragging {
            return Err("file drag requires a Windows desktop".into());
        }
        #[cfg(any(windows, test))]
        let mut drag = if let Some(file) = file {
            let drag_host = self
                .drag_host
                .as_ref()
                .ok_or("target user session unavailable for file drag-and-drop")?;
            let runtime = self
                .owner
                .state
                .lock()
                .unwrap()
                .runtime
                .upgrade()
                .ok_or("node closed")?;
            if !runtime.files.accepts_desktop_drop(&self.peer.to_string()) {
                return Err("file receive unavailable".into());
            }
            let owner = Arc::downgrade(&self.owner);
            let peer = self.peer;
            let selection = file.clone();
            let executor = tokio::runtime::Handle::current();
            #[cfg(windows)]
            let hold = {
                let hold_executor = executor.clone();
                let resources = runtime.resources.clone();
                let keep_id = selection.id().to_owned();
                Box::new(move || {
                    let token = CancellationToken::new();
                    let stop = token.clone();
                    hold_executor.spawn(async move {
                        let keep = async {
                            let mut stream = connect(&resources, peer).await?;
                            stream
                                .write_control(&Request::HoldDroppedFile { id: keep_id })
                                .await?;
                            if matches!(stream.read_control().await?, Reply::Holding) {
                                stop.cancelled().await;
                                stream.finish()?;
                            }
                            Ok::<(), ClientError>(())
                        };
                        tokio::select! {
                            _ = stop.cancelled() => {},
                            _ = keep => {},
                        }
                    });
                    token.drop_guard()
                }) as Box<dyn FnOnce() -> tokio_util::sync::DropGuard + Send>
            };
            let discard_resources = runtime.resources.clone();
            let transfer_cancel = CancellationToken::new();
            let discard_transfer = transfer_cancel.clone();
            let discard_id = selection.id().to_owned();
            let discard_executor = executor.clone();
            let discard = Box::new(move || {
                discard_transfer.cancel();
                discard_executor.spawn(async move {
                    let _ = tokio::time::timeout(
                        FOCUS_TIMEOUT,
                        drop_request(
                            &discard_resources,
                            peer,
                            Request::DiscardDroppedFile { id: discard_id },
                        ),
                    )
                    .await;
                });
            });
            let adapter = self.owner.state.lock().unwrap().drag_stream_adapter.clone();
            let focus = drag_cancel.expect("incoming file gesture owns cancellation");
            let drag = if let Some(adapter) = adapter {
                let receive: StreamDrop = Box::new(move |storage| {
                    let _entered = executor.enter();
                    owner
                        .upgrade()
                        .ok_or("node closed")?
                        .receive_companion_drop(peer, selection, storage, transfer_cancel)
                });
                adapter.prepare_streamed_drop(
                    file,
                    focus,
                    DropCallbacks {
                        save: Box::new(|_| Err("a companion drop requires stream storage".into())),
                        #[cfg(windows)]
                        claim: hold,
                        discard,
                    },
                    receive,
                )
            } else {
                let save: SaveDrop = Box::new(move |directory| {
                    let _entered = executor.enter();
                    owner.upgrade().ok_or("node closed")?.receive_drop(
                        peer,
                        selection,
                        directory,
                        Some(transfer_cancel),
                    )
                });
                drag_host.prepare_drop(
                    file,
                    focus,
                    DropCallbacks {
                        save,
                        #[cfg(windows)]
                        claim: hold,
                        discard,
                    },
                )
            };
            Some(tokio::select! {
                biased;
                _ = self.stop.token.cancelled() => return Ok(()),
                prepared = drag => prepared?,
            })
        } else {
            None
        };
        if let Some(approach) = &mut approach {
            approach.point = if let Some(point) = early_commit {
                point
            } else {
                write(&mut send, &Event::Ready { focus }, &self.stop.token).await?;
                let commit = tokio::select! {
                    _ = self.stop.token.cancelled() => return Ok(()),
                    event = tokio::time::timeout(FOCUS_TIMEOUT, read_event(&mut recv)) => event??,
                };
                match commit {
                    Some(Event::Commit { focus: id, point }) if id == focus => point,
                    _ => return Ok(()),
                }
            };
            let result = (|| {
                if self.host.monitors()?.as_slice() != monitors {
                    return Err(DesktopInputIssue::DisplayChanged.into());
                }
                let crossing = approach
                    .crossing(&self.arrangement)
                    .ok_or(DesktopInputIssue::NoSharedEdge)?;
                let landing = self
                    .arrangement
                    .landing(
                        self.local,
                        approach.desktop,
                        crossing.edge,
                        crossing.position,
                    )
                    .ok_or(DesktopInputIssue::NoSharedEdge)?;
                self.establish(Some(landing), dragging)
            })();
            if let Err(error) = result {
                write(
                    &mut send,
                    &Event::Aborted {
                        focus,
                        issue: handoff_issue(&error),
                        motion_blocked: false,
                    },
                    &self.stop.token,
                )
                .await?;
                send.finish()?;
                return Err(error);
            }
        } else {
            if self.host.monitors()?.as_slice() != monitors {
                return Err(DesktopInputIssue::DisplayChanged.into());
            }
            self.establish(Some(landing), dragging)?;
        }
        #[cfg(any(windows, test))]
        if let Some(drag) = &mut drag {
            drag.activate()?;
        }
        if approach.is_none() {
            write(&mut send, &Event::Ready { focus }, &self.stop.token).await?;
        }
        let mut sequence = 1;
        let mut confirmed = Instant::now();
        let watchdog = tokio::time::sleep_until((confirmed + FOCUS_TIMEOUT).into());
        tokio::pin!(watchdog);
        let mut report =
            tokio::time::interval_at(tokio::time::Instant::now() + perf::INTERVAL, perf::INTERVAL);
        report.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut perf = perf::Rx::new(inbox.is_some());
        let mut motion = inbox.map(MotionRx::new);
        let mut grants = InputGrants::new(confirmed, round_trip);
        let mut paused = false;
        let mut suppressed = HeldInput::default();
        let mut stall = None;
        let mut boundary: Option<Approach> = None;
        #[cfg(any(windows, test))]
        let mut released_drag: Option<Box<dyn IncomingDrag>> = None;
        let mut tick =
            tokio::time::interval_at((confirmed + GRANT_INTERVAL).into(), GRANT_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let incoming = tokio::select! {
                biased;
                _ = self.stop.token.cancelled() => break,
                _ = &mut watchdog => {
                    self.stop.end(DesktopInputEndReason::AckTimeout);
                    break;
                },
                _ = report.tick() => {
                    perf.tick();
                    continue;
                },
                _ = tick.tick() => {
                    let grant = grants.issue(Instant::now());
                    paused |= confirmed.elapsed() >= grants.valid_for;
                    write(&mut send, &Event::Grant { focus, grant, resync: paused }, &self.stop.token).await?;
                    continue;
                }
                received = read(&mut recv) => Ok(received?),
                delta = async { motion.as_mut().unwrap().receive(focus, &mut perf).await }, if motion.is_some() => Err(delta),
            };
            let (input, delta) = match incoming {
                Err(None) => {
                    motion = None;
                    perf.transport = "stream";
                    continue;
                }
                Err(Some(delta)) => {
                    if paused || confirmed.elapsed() >= grants.valid_for {
                        paused = true;
                        continue;
                    }
                    (None, delta)
                }
                Ok(event) => match event {
                    Event::Yield {
                        focus: leaving,
                        target,
                        edge,
                        monitors,
                    } if can_switch && leaving == focus => {
                        let pressed = self.pressed();
                        let point = if boundary
                            .as_ref()
                            .is_some_and(|candidate| candidate.edge == edge)
                            && pressed.keys.is_empty()
                            && pressed.buttons.is_empty()
                            && suppressed.keys.is_empty()
                            && suppressed.buttons.is_empty()
                        {
                            let at = self.host.cursor()?;
                            let proposed = Approach {
                                desktop: self.local,
                                edge,
                                point: at,
                                monitors: self.host.monitors()?,
                            };
                            self.arrangement
                                .desktop(self.local)
                                .filter(|local| local.monitors == proposed.monitors)
                                .and_then(|_| {
                                    proposed.project(&self.layout.arrangement, target, monitors)
                                })
                                .map(|_| at)
                        } else {
                            None
                        };
                        if point.is_some() {
                            self.release();
                            self.host.resume_local(self.generation);
                        }
                        write(
                            &mut send,
                            &Event::Released { focus, point },
                            &self.stop.token,
                        )
                        .await?;
                        if point.is_some() {
                            self.stop.end(DesktopInputEndReason::Returned);
                            self.finish();
                            send.finish()?;
                            return Ok(());
                        }
                        continue;
                    }
                    Event::Resume {
                        focus: target,
                        grant,
                        sequence: next,
                        held,
                        motion_epoch,
                    } if target == focus => {
                        if next < sequence || !grants.fresh(grant, Instant::now()) {
                            continue;
                        }
                        stall = None;
                        if let (Some(motion), Some(epoch)) = (&mut motion, motion_epoch) {
                            motion.resume(epoch);
                        }
                        let mut pressed = self.pressed();
                        let releases = held.releases(&pressed.keys, &pressed.buttons);
                        if releases
                            .iter()
                            .any(|input| matches!(input, Input::Button { down: false, .. }))
                        {
                            for down in [true, false] {
                                self.inject(Input::Key {
                                    key: ESCAPE_KEY,
                                    down,
                                })?;
                            }
                            pressed.keys.remove(&ESCAPE_KEY);
                        }
                        for release in releases {
                            self.inject(release)?;
                        }
                        #[cfg(any(windows, test))]
                        if !held.dragging && drag.take().is_some() {
                            self.set_dragging(false);
                        }
                        suppressed.keys = held.keys.difference(&pressed.keys).copied().collect();
                        suppressed.buttons =
                            held.buttons.difference(&pressed.buttons).copied().collect();
                        confirmed = Instant::now();
                        watchdog.as_mut().reset((confirmed + FOCUS_TIMEOUT).into());
                        sequence = next;
                        paused = false;
                        continue;
                    }
                    Event::Ack {
                        focus: target,
                        grant,
                    } if target == focus => {
                        if !paused && grants.fresh(grant, Instant::now()) {
                            confirmed = Instant::now();
                            watchdog.as_mut().reset((confirmed + FOCUS_TIMEOUT).into());
                        }
                        continue;
                    }
                    Event::Ordered {
                        focus: target,
                        grant,
                        sequence: received,
                        input,
                        motion_fence,
                    } if target == focus => {
                        // Never inject a click, keystroke or drop retained by a stalled stream.
                        if paused || !grants.fresh(grant, Instant::now()) {
                            paused = true;
                            continue;
                        }
                        if received < sequence {
                            continue;
                        }
                        if received != sequence {
                            return Err("desktop input sequence has a gap".into());
                        }
                        sequence = sequence
                            .checked_add(1)
                            .ok_or("desktop input sequence exhausted")?;
                        let recovered = match motion_fence {
                            Some(fence) => motion
                                .as_mut()
                                .ok_or("unnegotiated desktop motion fence")?
                                .reconcile(fence)?,
                            None => Point::default(),
                        };
                        if motion_fence.is_some_and(|fence| fence.stream_only) {
                            motion = None;
                            perf.transport = "stream";
                        }
                        if let Input::Motion(delta) = input {
                            perf.stream_motion(motion_fence.is_none());
                            (None, recovered.translated(delta))
                        } else {
                            if recovered != Point::default() {
                                perf.stream_motion(false);
                            }
                            (Some(input), recovered)
                        }
                    }
                    Event::Leave { focus: target } if target == focus => {
                        self.stop.end(DesktopInputEndReason::PeerReleased);
                        break;
                    }
                    _ => return Err("invalid desktop input focus event".into()),
                },
            };
            // OLE still needs the actual pointer at the latched position, but
            // a reliable input sharing a motion fence must still be handled.
            #[cfg(any(windows, test))]
            let delta = if released_drag
                .as_ref()
                .is_some_and(|drag| drag.release_pending())
            {
                stall = None;
                Point::default()
            } else {
                if released_drag.take().is_some() {
                    self.finish_drag(false);
                }
                delta
            };
            if delta != Point::default() {
                let (before, at, attempted, key_held, button_held) =
                    self.move_pointer(monitors, delta, &mut perf).await?;
                let step = Point::new(delta.x.signum(), delta.y.signum());
                if input.is_some()
                    || before != at
                    || attempted.is_some()
                    || !monitors
                        .iter()
                        .any(|monitor| monitor.contains(before.translated(step)))
                {
                    stall = None;
                } else if MotionStall::observe(&mut stall, at, delta, Instant::now()) {
                    self.stop.end(DesktopInputEndReason::MotionBlocked);
                    self.finish();
                    write(
                        &mut send,
                        &Event::Aborted {
                            focus,
                            issue: DesktopInputIssue::PermissionDenied,
                            motion_blocked: true,
                        },
                        &self.owner.stop,
                    )
                    .await?;
                    send.finish()?;
                    return Ok(());
                }
                #[cfg(any(windows, test))]
                let dragging_file = drag.is_some();
                #[cfg(not(any(windows, test)))]
                let dragging_file = false;
                let can_cross = dragging_file || (!button_held && suppressed.buttons.is_empty());
                if let Some(edge) = attempted
                    && can_cross
                    && !can_switch
                    && let Some(crossing) =
                        self.arrangement.crossing(self.local, at, edge.outward(1))
                    && crossing.target == self.peer
                {
                    #[cfg(any(windows, test))]
                    drop(drag.take());
                    self.release();
                    self.stop.end(DesktopInputEndReason::Returned);
                    write(
                        &mut send,
                        &Event::Edge {
                            focus,
                            edge: crossing.edge,
                            position: crossing.position,
                        },
                        &self.owner.stop,
                    )
                    .await?;
                    break;
                }
                if can_switch {
                    let current = attempted
                        .or_else(|| boundary.as_ref().map(|previous| previous.edge))
                        .filter(|edge| {
                            can_cross
                                && !key_held
                                && suppressed.keys.is_empty()
                                && leaving_edge(monitors, at, edge.outward(1))
                                    .is_some_and(|(actual, _, _)| actual == *edge)
                        })
                        .map(|edge| Approach {
                            desktop: self.local,
                            edge,
                            point: at,
                            monitors: monitors.clone(),
                        })
                        .filter(|approach| {
                            neighbours(&self.layout.arrangement, approach)
                                .next()
                                .is_some()
                        });
                    if boundary != current {
                        write(
                            &mut send,
                            &Event::Boundary {
                                focus,
                                approach: current.clone(),
                            },
                            &self.stop.token,
                        )
                        .await?;
                        boundary = current;
                    }
                }
            } else if input.is_some() {
                stall = None;
            }
            if let Some(input) = input.filter(|input| !suppressed.suppress(*input)) {
                #[cfg(any(windows, test))]
                if let Some(incoming) = &mut drag {
                    match input {
                        Input::Button {
                            button: Button::Left,
                            down: false,
                        } => {
                            // The motion fence above queues the final move.
                            // AgentDesktopHost::cursor fences its physical echo,
                            // rather than latching the projected motion point.
                            if release_at_cursor(self.host.as_ref(), incoming.as_ref(), &self.stop)
                                .is_ok()
                            {
                                self.finish_drag(true);
                                released_drag = drag.take();
                            } else {
                                self.owner.state.lock().unwrap().drop_error =
                                    Some("File drop failed".into());
                                drag.take();
                                self.finish_drag(false);
                            }
                            self.set_dragging(false);
                            continue;
                        }
                        Input::Key {
                            key: ESCAPE_KEY,
                            down: true,
                        } => {
                            self.stop.end(DesktopInputEndReason::Escape);
                            break;
                        }
                        _ => {}
                    }
                }
                self.inject(input)?;
                if can_switch
                    && matches!(
                        input,
                        Input::Key { down: true, .. } | Input::Button { down: true, .. }
                    )
                    && boundary.take().is_some()
                {
                    write(
                        &mut send,
                        &Event::Boundary {
                            focus,
                            approach: None,
                        },
                        &self.stop.token,
                    )
                    .await?;
                }
            }
        }
        self.finish();
        drop(perf);
        notify_leave(&mut send, focus).await;
        Ok(())
    }

    #[cfg(any(windows, target_os = "linux", test))]
    fn place_local(&self, at: Point) -> Result<(), ClientError> {
        let _state = self.owner.state.lock().unwrap();
        if self.stop.token.is_cancelled() {
            return Err("desktop control ended".into());
        }
        Ok(self.host.place(at)?)
    }

    async fn move_pointer(
        &self,
        monitors: &[Rect],
        delta: Point,
        perf: &mut perf::Rx,
    ) -> Result<(Point, Point, Option<Edge>, bool, bool), ClientError> {
        let host = self.host.clone();
        let owner = self.owner.clone();
        let generation = self.generation;
        let stop = self.stop.clone();
        // One batch per focus. Do not let a delayed worker submit to the
        // next generation, or let a click overtake physical confirmation.
        let (before, after, key_held, button_held, started) =
            tokio::task::spawn_blocking(move || {
                let before = host.cursor()?;
                let (key_held, button_held, started, position) = {
                    let state = owner.state.lock().unwrap();
                    let focus = state
                        .focus
                        .as_ref()
                        .filter(|f| f.generation == generation && !stop.token.is_cancelled())
                        .ok_or("desktop control ended")?;
                    let started = Instant::now();
                    let position = host.inject_motion(delta)?;
                    (
                        !focus.pressed.keys.is_empty(),
                        !focus.pressed.buttons.is_empty(),
                        started,
                        position,
                    )
                };
                let after = match position {
                    Some(at) => at,
                    None => host.cursor()?,
                };
                Ok::<_, ClientError>((before, after, key_held, button_held, started))
            })
            .await??;
        perf.injected(started);
        if self.stop.token.is_cancelled() {
            return Err("desktop control ended".into());
        }
        let edge = relative_edge(monitors, before, after, delta);
        Ok((before, after, edge, key_held, button_held))
    }

    fn inject(&self, input: Input) -> Result<(), ClientError> {
        let mut state = self.owner.state.lock().unwrap();
        if self.stop.token.is_cancelled() {
            return Err("desktop control ended".into());
        }
        let pressed = &mut state.focus.as_mut().expect("focus owned by lease").pressed;
        if !self
            .owner
            .should_propagate_input(input, |key| pressed.keys.contains(&key))
        {
            return Ok(());
        }
        match input {
            Input::Key { key, down: false } if !pressed.keys.contains(&key) => return Ok(()),
            Input::Button {
                button,
                down: false,
            } if !pressed.buttons.contains(&button) => return Ok(()),
            _ => {}
        }
        self.host.inject(input)?;
        match input {
            Input::Key { key, down: true } => {
                pressed.keys.insert(key);
            }
            Input::Key { key, down: false } => {
                pressed.keys.remove(&key);
            }
            Input::Button { button, down: true } => {
                pressed.buttons.insert(button);
            }
            Input::Button {
                button,
                down: false,
            } => {
                pressed.buttons.remove(&button);
            }
            Input::Motion(_) | Input::Wheel { .. } => {}
        }
        Ok(())
    }

    fn pressed(&self) -> HeldInput {
        let state = self.owner.state.lock().unwrap();
        state
            .focus
            .as_ref()
            .filter(|focus| focus.generation == self.generation)
            .map_or_else(HeldInput::default, |focus| focus.pressed.clone())
    }

    #[cfg(any(windows, test))]
    fn set_dragging(&self, dragging: bool) {
        let mut state = self.owner.state.lock().unwrap();
        if let Some(focus) = state
            .focus
            .as_mut()
            .filter(|focus| focus.generation == self.generation)
        {
            focus.dragging = dragging;
        }
    }

    fn release(&self) {
        let mut state = self.owner.state.lock().unwrap();
        if let Some(focus) = state
            .focus
            .as_mut()
            .filter(|focus| focus.generation == self.generation)
        {
            NativeDesktopInput::release_pressed(self.host.as_ref(), &mut focus.pressed);
        }
    }

    fn finish(&self) {
        let state = self.owner.state.lock().unwrap();
        if state
            .focus
            .as_ref()
            .is_some_and(|focus| focus.generation == self.generation)
        {
            NativeDesktopInput::end_focus(state, DesktopInputEndReason::Disconnected);
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.finish();
    }
}

#[cfg(any(windows, target_os = "linux", test))]
async fn cancelled_if_present(token: &Option<CancellationToken>) {
    if let Some(token) = token {
        token.cancelled().await;
    } else {
        std::future::pending::<()>().await;
    }
}

#[cfg(any(windows, target_os = "linux", test))]
pub(crate) const DRAG_EDGE_RADIUS: i32 = 16;

#[cfg(any(windows, target_os = "linux", test))]
fn should_clear_armed_edge(armed: Point, cursor: Point, left_held: bool) -> bool {
    !left_held
        || armed.x.abs_diff(cursor.x) > DRAG_EDGE_RADIUS as u32
        || armed.y.abs_diff(cursor.y) > DRAG_EDGE_RADIUS as u32
}

#[cfg(any(windows, target_os = "linux", test))]
fn drag_edge_point(monitors: &[Rect], monitor: Rect, edge: Edge, cursor: Point) -> Option<Point> {
    if !monitor.contains(cursor) {
        return None;
    }
    let inside = match edge {
        Edge::Left | Edge::Top => edge.line(monitor),
        Edge::Right | Edge::Bottom => edge.line(monitor) - 1,
    };
    let (_, along) = edge.coordinates(cursor);
    let point = edge.point(inside, along);
    (!should_clear_armed_edge(point, cursor, true)
        && leaving_edge(monitors, point, edge.outward(1))
            .is_some_and(|(actual, _, _)| actual == edge))
    .then_some(point)
}

#[cfg(any(windows, test))]
fn release_at_cursor(
    host: &dyn DesktopHost,
    drag: &dyn IncomingDrag,
    focus: &FocusStop,
) -> io::Result<()> {
    let point = host.cursor()?;
    drag.release(point, focus);
    Ok(())
}

fn relative_edge(monitors: &[Rect], before: Point, after: Point, delta: Point) -> Option<Edge> {
    // The projected raw delta can select a corner, but native pointer speed
    // determines whether Windows actually reached it. Probe one pixel beyond
    // the observed cursor to distinguish an outer seam from a local monitor.
    let at_edge = |edge: Edge| {
        leaving_edge(monitors, after, edge.outward(1)).is_some_and(|(actual, _, _)| actual == edge)
    };
    leaving_edge(monitors, before, delta)
        .map(|(edge, _, _)| edge)
        .filter(|&edge| at_edge(edge))
        .or_else(|| {
            [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom]
                .into_iter()
                .find(|&edge| {
                    let step = edge.outward(1);
                    (step.x != 0 && step.x == delta.x.signum()
                        || step.y != 0 && step.y == delta.y.signum())
                        && at_edge(edge)
                })
        })
}

async fn notify_leave(send: &mut DataWriter, focus: u64) {
    let _ = tokio::time::timeout(WRITE_BUDGET, send.write_control(&Event::Leave { focus })).await;
    let _ = send.finish();
}

async fn read(recv: &mut DataReader) -> Result<Event, ClientError> {
    read_event(recv)
        .await?
        .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof).into())
}

async fn read_event(recv: &mut DataReader) -> Result<Option<Event>, ClientError> {
    let Some(bytes) = recv.read_chunk_without_timeout().await? else {
        return Ok(None);
    };
    // A resume record can include the pressed physical keyboard and mouse set.
    if bytes.len() > 8192 {
        return Err("desktop input event too large".into());
    }
    Ok(Some(serde_json::from_slice(&bytes)?))
}

async fn write(
    send: &mut DataWriter,
    event: &Event,
    cancel: &CancellationToken,
) -> Result<(), ClientError> {
    let bytes = serde_json::to_vec(event)?;
    tokio::select! {
        _ = cancel.cancelled() => Err("desktop control ended".into()),
        result = tokio::time::timeout(WRITE_BUDGET, send.write_chunk(&bytes)) => Ok(result??),
    }
}

impl NativeClient {
    #[cfg(any(windows, target_os = "linux"))]
    pub async fn install_desktop_input(&self) -> Result<(), ClientError> {
        let runtime = self.runtime();
        runtime.require_ready()?;
        runtime.desktop_input.install(&runtime).await?;
        runtime
            .policy
            .commit_desktop_input(&runtime.desktop_input, None)
            .await
    }

    #[cfg(any(windows, test))]
    pub(crate) async fn install_desktop_input_with_hosts(
        &self,
        captured: Arc<CaptureQueue>,
        host: Arc<dyn DesktopHost>,
        drag_host: Option<Arc<dyn DesktopDragHost>>,
    ) -> Result<(), ClientError> {
        let runtime = self.runtime();
        runtime.require_ready()?;
        runtime
            .desktop_input
            .install_with_hosts(&runtime, captured, host, drag_host)?;
        runtime
            .policy
            .commit_desktop_input(&runtime.desktop_input, None)
            .await
    }

    #[cfg(any(windows, target_os = "linux", test))]
    #[allow(dead_code)]
    pub(crate) async fn suspend_desktop_input_for_stream(
        &self,
        peer: VerifyingKey,
    ) -> StreamInputSuspension {
        self.runtime().desktop_input.suspend_for_stream(peer).await
    }

    pub fn desktop_input_status(&self) -> DesktopInputStatus {
        self.runtime().desktop_input.status()
    }

    pub fn set_desktop_input_sync_lock_screen(&self, enabled: bool) {
        self.runtime().desktop_input.set_sync_lock_screen(enabled);
    }

    pub fn desktop_input_sync_lock_screen(&self) -> bool {
        self.runtime().desktop_input.sync_lock_screen()
    }

    /// Check whether a HID key event `(page, usage, down)` should propagate under
    /// the current `sync_lock_screen` toggle given the currently held `(page, usage)` keys.
    pub fn desktop_input_allows_hid_key(
        &self,
        page: u16,
        usage: u16,
        down: bool,
        held_keys: &[(u16, u16)],
    ) -> bool {
        let input = Input::Key {
            key: PhysicalKey { page, usage },
            down,
        };
        self.runtime().desktop_input.should_propagate_input(
            input,
            |key| held_keys.contains(&(key.page, key.usage)),
        )
    }

    /// Record per-display refresh rates (`Hz`) for `peer` so idle status
    /// snapshots expose `"W×H · Hz"` without opening a desktop stream.
    pub fn set_desktop_input_display_refresh_hz(
        &self,
        peer: VerifyingKey,
        refresh_hz: Vec<Option<u16>>,
    ) {
        self.runtime()
            .desktop_input
            .remember_display_refresh_hz(peer, &refresh_hz);
    }

    /// Release local capture or incoming control without waiting for the peer.
    /// Returns false if there was no active or pending focus to release.
    pub fn force_release_desktop_input(&self) -> bool {
        let runtime = self.runtime();
        let state = runtime.desktop_input.state.lock().unwrap();
        NativeDesktopInput::end_focus(state, DesktopInputEndReason::ForceReleased)
    }

    pub async fn refresh_desktop_input_display(
        &self,
        peer: VerifyingKey,
    ) -> Result<(), ClientError> {
        let runtime = self.runtime();
        runtime.require_ready()?;
        let monitors = tokio::time::timeout(
            FOCUS_TIMEOUT,
            describe_display(&runtime.resources, peer, false, false),
        )
        .await??;
        runtime.desktop_input.remember_display(peer, &monitors);
        Ok(())
    }

    pub async fn save_desktop_input_layout(
        &self,
        placements: Vec<Placement>,
        expected: Option<DesktopLayoutVersion>,
    ) -> Result<DesktopLayoutVersion, ClientError> {
        let runtime = self.runtime();
        runtime.require_ready()?;
        let layout = Arrangement::new(placements).map_err(|_| "屏幕布局重叠或设备数量无效。")?;
        tokio::time::timeout(
            Duration::from_secs(5),
            runtime
                .desktop_input
                .save_arrangement(&runtime.resources, expected, layout),
        )
        .await?
    }

    pub async fn set_desktop_input_enabled(&self, enabled: bool) -> Result<(), ClientError> {
        let runtime = self.runtime();
        runtime.require_ready()?;
        runtime
            .policy
            .commit_desktop_input(&runtime.desktop_input, Some(enabled))
            .await?;
        if enabled {
            self.ensure_members_default_allow(crate::service_policy::Service::DesktopInput)
                .await;
        }
        Ok(())
    }

    pub async fn arrange_desktop_input(
        &self,
        peer: VerifyingKey,
        edge: Edge,
        offset: i32,
    ) -> Result<(), ClientError> {
        let runtime = self.runtime();
        runtime.require_ready()?;
        tokio::time::timeout(
            Duration::from_secs(5),
            runtime
                .desktop_input
                .arrange(&runtime.resources, peer, edge, offset),
        )
        .await?
    }

    pub async fn set_desktop_input_permission(
        &self,
        peer: VerifyingKey,
        allowed: bool,
    ) -> Result<(), ClientError> {
        self.set_local_service_peer_rule(SERVICE, peer, allowed)
            .await
    }
}

/// Exercise the member requests from an already released gesture, without a desktop host.
#[cfg(test)]
pub(crate) async fn assert_failed_drop_roundtrip(
    sender: &NativeClient,
    receiver: &NativeClient,
    files: OwnedFileSelection,
    target: PathBuf,
) -> Result<(), ClientError> {
    use crate::file_transfer::FileError;

    let from = sender.status().await.node.node_id;
    let to = receiver.status().await.node.node_id;
    let selection = files.drag_descriptor()?;
    let id = selection.id().to_owned();
    for client in [sender, receiver] {
        let runtime = client.runtime();
        runtime.desktop_input.state.lock().unwrap().runtime = Arc::downgrade(&runtime);
    }
    let runtime = receiver.runtime();
    assert!(matches!(
        drop_request(
            &runtime.resources,
            from,
            Request::TakeDroppedFile { id: id.clone() }
        )
        .await?,
        Reply::Rejected
    ));
    sender
        .runtime()
        .desktop_input
        .state
        .lock()
        .unwrap()
        .released
        .insert(
            id.clone(),
            ReleasedSelection {
                peer: to,
                files,
                released_at: Instant::now(),
                holder: Default::default(),
            },
        );
    let outcome = runtime
        .desktop_input
        .receive_drop(from, selection, target, None)?;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(30), outcome).await??,
        Err(FileError::SourceFailed.to_string())
    );
    assert!(matches!(
        drop_request(&runtime.resources, from, Request::DroppedFileResult { id }).await?,
        Reply::DropFinished(Err(FileError::SourceFailed))
    ));
    Ok(())
}

#[cfg(test)]
#[test]
fn handoff_never_splits_a_local_chord_or_a_left_drag() {
    assert!(!can_route_presses(2, false, false));
    assert!(!can_route_presses(1, false, false));
    assert!(can_route_presses(0, false, false));
    assert!(can_route_presses(1, true, true));
    assert!(!can_route_presses(2, true, true));
    assert!(!can_route_presses(1, false, true));
    let escape = Input::Key {
        key: PhysicalKey {
            page: 7,
            usage: 0x29,
        },
        down: true,
    };
    assert!(force_return(escape, |key| matches!(key.usage, 0xe0 | 0xe2)));
    assert!(!force_return(escape, |key| key.usage == 0xe2));
}

#[cfg(test)]
#[test]
fn lock_screen_hotkey_detection_respects_combos_and_plain_keys() {
    let key_l_down = Input::Key {
        key: PhysicalKey {
            page: 7,
            usage: 0x0f,
        },
        down: true,
    };
    let key_l_up = Input::Key {
        key: PhysicalKey {
            page: 7,
            usage: 0x0f,
        },
        down: false,
    };
    let key_q_down = Input::Key {
        key: PhysicalKey {
            page: 7,
            usage: 0x14,
        },
        down: true,
    };
    let consumer_lock_down = Input::Key {
        key: PhysicalKey {
            page: 0x0c,
            usage: 0x019e,
        },
        down: true,
    };
    // Plain L and key-up are never lock-screen hotkeys.
    assert!(!is_lock_screen_hotkey(key_l_down, |_| false));
    assert!(!is_lock_screen_hotkey(key_l_up, |k| k.usage == 0xe3));
    // Win+L / Super+L (Left or Right Meta + L)
    assert!(is_lock_screen_hotkey(key_l_down, |k| {
        k == PhysicalKey { page: 7, usage: 0xe3 }
    }));
    assert!(is_lock_screen_hotkey(key_l_down, |k| {
        k == PhysicalKey { page: 7, usage: 0xe7 }
    }));
    // Ctrl+Alt+L
    assert!(is_lock_screen_hotkey(key_l_down, |k| {
        k.page == 7 && matches!(k.usage, 0xe0 | 0xe2)
    }));
    // Ctrl+L alone is NOT a lock-screen hotkey (browser focus address bar).
    assert!(!is_lock_screen_hotkey(key_l_down, |k| {
        k == PhysicalKey { page: 7, usage: 0xe0 }
    }));
    // macOS Ctrl+Cmd+Q
    assert!(is_lock_screen_hotkey(key_q_down, |k| {
        k.page == 7 && matches!(k.usage, 0xe0 | 0xe3)
    }));
    // Plain Cmd+Q is not lock-screen
    assert!(!is_lock_screen_hotkey(key_q_down, |k| {
        k == PhysicalKey { page: 7, usage: 0xe3 }
    }));
    // Dedicated HID Consumer Screen Lock key
    assert!(is_lock_screen_hotkey(consumer_lock_down, |_| false));
}

#[cfg(test)]
mod drop_tests;

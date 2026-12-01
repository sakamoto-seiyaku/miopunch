use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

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

const WRITE_BUDGET: Duration = Duration::from_secs(1);
const SERVICE: Service = Service::DesktopInput;
const GRANT_INTERVAL: Duration = Duration::from_millis(200);
const INPUT_FRESHNESS: Duration = Duration::from_millis(600);
const FOCUS_TIMEOUT: Duration = Duration::from_secs(2);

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

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DesktopInputStatus {
    pub capable: bool,
    pub enabled: bool,
    pub available: bool,
    pub drop_error: Option<String>,
    pub arrangement: Option<Arrangement>,
    pub layout_version: Option<DesktopLayoutVersion>,
    pub controlling: Option<VerifyingKey>,
    pub controlled_by: Option<VerifyingKey>,
    pub permitted_members: BTreeSet<VerifyingKey>,
    pub display_sizes: BTreeMap<VerifyingKey, Vec<Rect>>,
    pub handoff_issue: Option<(VerifyingKey, DesktopInputIssue)>,
}

pub type DesktopLayoutVersion = (u64, VerifyingKey);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopInputIssue {
    Unavailable,
    PermissionDenied,
    Busy,
    LayoutChanged,
    NoSharedEdge,
    AmbiguousEdge,
    DisplayChanged,
    Transport,
    InputQueueFull,
}

impl std::fmt::Display for DesktopInputIssue {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl std::error::Error for DesktopInputIssue {}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Settings {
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
}

#[derive(Serialize, Deserialize)]
enum Request {
    Describe,
    DescribeLayout,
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
    Arranged,
    DropFinished(Result<crate::file_transfer::FileReceipt, crate::file_transfer::FileError>),
    Accepted {
        gesture: u64,
        focus: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        monitors: Option<Vec<Rect>>,
    },
    Rejected,
    Declined(DesktopInputIssue),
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

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct HeldInput {
    pub keys: BTreeSet<PhysicalKey>,
    pub buttons: BTreeSet<Button>,
    pub dragging: bool,
}

impl HeldInput {
    // Only release presses previously injected by this receiver. A press
    // made during the pause never becomes a fresh click or keystroke.
    fn releases(&self, keys: &BTreeSet<PhysicalKey>, buttons: &BTreeSet<Button>) -> Vec<Input> {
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
pub(crate) enum Capture {
    Motion {
        cursor: Point,
        delta: Point,
        left_held: bool,
    },
    FileDrag {
        cursor: Point,
        delta: Point,
        paths: Vec<PathBuf>,
        live: CancellationToken,
    },
    Event {
        generation: u64,
        captured_at: Instant,
        input: Input,
    },
}

#[cfg(any(windows, test))]
#[derive(Default)]
pub(crate) struct CaptureQueue {
    state: Mutex<CaptureQueueState>,
    ready: tokio::sync::Notify,
}

#[cfg(any(windows, test))]
#[derive(Default)]
struct CaptureQueueState {
    events: std::collections::VecDeque<Capture>,
    overflow: Option<u64>,
}

#[cfg(any(windows, test))]
impl CaptureQueue {
    pub(crate) fn push(&self, event: Capture) -> bool {
        let mut state = self.state.lock().unwrap();
        if let Capture::Event {
            generation,
            captured_at,
            input: Input::Motion(delta),
        } = &event
            && let Some(Capture::Event {
                generation: previous,
                captured_at: first,
                input: Input::Motion(total),
            }) = state.events.back_mut()
            && generation == previous
            && captured_at.saturating_duration_since(*first) <= Duration::from_millis(8)
        {
            *total = total.translated(*delta);
            return true;
        }
        if state.events.len() == 256 {
            let priority = match &event {
                Capture::Motion { .. }
                | Capture::Event {
                    input: Input::Motion(_),
                    ..
                } => return true,
                Capture::Event { generation, .. } => Some(*generation),
                Capture::FileDrag { .. } => None,
            };
            let obsolete_motion = state.events.iter().position(|queued| {
                matches!(
                    queued,
                    Capture::Motion { .. }
                        | Capture::Event {
                            input: Input::Motion(_),
                            ..
                        }
                )
            });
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

    async fn recv(&self) -> Capture {
        loop {
            let ready = self.ready.notified();
            if let Some(event) = self.state.lock().unwrap().events.pop_front() {
                return event;
            }
            ready.await;
        }
    }

    #[cfg(windows)]
    fn clear(&self) {
        self.state.lock().unwrap().events.clear();
    }

    fn overflowed(&self, generation: u64) -> bool {
        self.state.lock().unwrap().overflow.take() == Some(generation)
    }
}

pub(crate) trait DesktopHost: Send + Sync {
    fn interactive(&self) -> bool;
    fn monitors(&self) -> io::Result<Vec<Rect>>;
    fn monitor_snapshot(&self) -> Arc<[Rect]> {
        self.monitors().unwrap_or_default().into()
    }
    fn cursor(&self) -> io::Result<Point>;
    fn capture(&self, enabled: bool);
    #[cfg(windows)]
    fn route(&self, generation: u64, cancellation: CancellationToken, dragging: bool) -> bool;
    #[cfg(windows)]
    fn arm_drag_edge(&self, cursor: Point, delta: Point);
    #[cfg(windows)]
    fn held_input(&self) -> (Instant, HeldInput);
    fn receive_route(&self, generation: u64, cancellation: CancellationToken) -> bool;
    fn resume_local(&self, generation: u64);
    fn place(&self, point: Point) -> io::Result<()>;
    fn inject(&self, event: Input) -> io::Result<()>;
    fn release(&self, event: Input);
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
    cancel: CancellationToken,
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

struct State {
    settings: Settings,
    host: Option<Arc<dyn DesktopHost>>,
    access: Option<ServiceAccess>,
    focus: Option<Focus>,
    next_generation: u64,
    runtime: std::sync::Weak<crate::native_client::NativeClientRuntime>,
    released: BTreeMap<String, ReleasedSelection>,
    drop_error: Option<String>,
    displays: BTreeMap<VerifyingKey, Vec<Rect>>,
    handoff_issue: Option<(VerifyingKey, DesktopInputIssue)>,
}

pub(crate) struct NativeDesktopInput {
    path: PathBuf,
    state: Mutex<State>,
    stop: CancellationToken,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

pub(crate) struct DesktopInputOwner(pub(crate) Arc<NativeDesktopInput>);

impl Drop for DesktopInputOwner {
    fn drop(&mut self) {
        self.0.stop();
    }
}

impl NativeDesktopInput {
    pub(crate) fn open(path: PathBuf) -> Result<Arc<Self>, ClientError> {
        let settings = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Settings::default(),
            Err(error) => return Err(error.into()),
        };
        Ok(Arc::new(Self {
            path,
            state: Mutex::new(State {
                settings,
                host: None,
                access: None,
                focus: None,
                next_generation: 1,
                runtime: Default::default(),
                released: BTreeMap::new(),
                drop_error: None,
                displays: BTreeMap::new(),
                handoff_issue: None,
            }),
            stop: CancellationToken::new(),
            tasks: Mutex::new(Vec::new()),
        }))
    }

    pub(crate) fn capability(&self) -> (bool, bool) {
        let state = self.state.lock().unwrap();
        let capable = state.host.is_some();
        (capable, capable && state.settings.enabled)
    }

    fn status(&self) -> DesktopInputStatus {
        let state = self.state.lock().unwrap();
        let host = state.host.as_ref();
        let focus = state
            .focus
            .as_ref()
            .filter(|focus| focus.established && !focus.cancel.is_cancelled());
        let mut display_sizes = state.displays.clone();
        if let (Some(access), Some(host)) = (&state.access, host) {
            display_sizes.insert(access.local, host.monitor_snapshot().to_vec());
        }
        DesktopInputStatus {
            capable: host.is_some(),
            enabled: host.is_some() && state.settings.enabled,
            available: host.is_some_and(|host| host.interactive()),
            drop_error: state.drop_error.clone(),
            arrangement: state
                .settings
                .layout
                .as_ref()
                .map(|layout| layout.arrangement.clone()),
            layout_version: state.settings.layout.as_ref().map(SavedLayout::version),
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
            display_sizes,
            handoff_issue: state.handoff_issue,
        }
    }

    fn report_handoff(&self, peer: VerifyingKey, issue: DesktopInputIssue) {
        let mut state = self.state.lock().unwrap();
        if state.handoff_issue != Some((peer, issue)) {
            state.handoff_issue = Some((peer, issue));
            crate::connection_coordinator::connection_diagnostic::emit_link(serde_json::json!({
                "event": "desktop-input-handoff",
                "peer": peer,
                "result": issue,
            }));
        }
    }

    fn remember_display(&self, peer: VerifyingKey, monitors: &[Rect]) {
        if valid_monitors(monitors) {
            self.state
                .lock()
                .unwrap()
                .displays
                .insert(peer, monitors.to_vec());
        }
    }

    pub(crate) fn enforce_access(&self, access: &ServiceAccess) {
        let mut state = self.state.lock().unwrap();
        if let Some(focus) = &state.focus
            && (!desktop_declared(access, access.local)
                || !permitted(access, focus.peer, focus.direction))
        {
            focus.cancel.cancel();
        }
        state.released.retain(|_, file| access.can_send(file.peer));
        state.access = Some(access.clone());
    }

    fn set_enabled(&self, enabled: bool) -> Result<(), ClientError> {
        let mut state = self.state.lock().unwrap();
        let host = state
            .host
            .clone()
            .ok_or("desktop input is unavailable on this host")?;
        let settings = Settings {
            enabled,
            layout: state.settings.layout.clone(),
        };
        self.save(&mut state, settings)?;
        if let Some(focus) = &state.focus
            && !enabled
        {
            focus.cancel.cancel();
        }
        host.capture(enabled);
        Ok(())
    }

    fn save(&self, state: &mut State, settings: Settings) -> Result<(), ClientError> {
        crate::native_files::write_private_atomic(&self.path, &serde_json::to_vec(&settings)?)?;
        state.settings = settings;
        state.handoff_issue = None;
        Ok(())
    }

    fn stop(&self) {
        self.stop.cancel();
        let mut state = self.state.lock().unwrap();
        if let Some(focus) = &state.focus {
            focus.cancel.cancel();
        }
        state.released.clear();
        if let Some(host) = state.host.take() {
            host.capture(false);
        }
    }

    pub(crate) async fn close(&self) {
        self.stop();
        let tasks = std::mem::take(&mut *self.tasks.lock().unwrap());
        for task in tasks {
            let _ = task.await;
        }
    }

    #[cfg(windows)]
    fn install(
        self: &Arc<Self>,
        runtime: &Arc<crate::native_client::NativeClientRuntime>,
    ) -> Result<(), ClientError> {
        let mut state = self.state.lock().unwrap();
        if state.host.is_some() {
            return Ok(());
        }
        if self.stop.is_cancelled() {
            return Err("desktop input host is closed".into());
        }
        let captured = Arc::new(CaptureQueue::default());
        let host = crate::windows_desktop_input::WindowsInput::start(captured.clone())?;
        host.capture(state.settings.enabled);
        state.runtime = Arc::downgrade(runtime);
        state.host = Some(Arc::new(host));
        self.tasks.lock().unwrap().extend([
            tokio::spawn(Arc::clone(self).capture_loop(runtime.resources.clone(), captured)),
            tokio::spawn(Arc::clone(self).maintain_layout(Arc::downgrade(runtime))),
        ]);
        Ok(())
    }

    fn host_and_access(&self) -> Result<(Arc<dyn DesktopHost>, ServiceAccess), ClientError> {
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
        if state.focus.is_some() {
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
        let cancel = self.stop.child_token();
        state.focus = Some(Focus {
            generation,
            peer,
            direction,
            established: false,
            cancel: cancel.clone(),
        });
        Ok(Lease {
            owner: self.clone(),
            host,
            generation,
            local,
            peer,
            direction,
            cancel,
            layout,
            arrangement,
            keys: BTreeSet::new(),
            buttons: BTreeSet::new(),
        })
    }

    async fn arrange(
        &self,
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
    }

    async fn save_arrangement(
        &self,
        resources: &ResourceEndpoint,
        expected: Option<DesktopLayoutVersion>,
        arrangement: Arrangement,
    ) -> Result<(), ClientError> {
        let (_, access) = self.host_and_access()?;
        if arrangement.desktop(access.local).is_none()
            || !arrangement
                .placements()
                .iter()
                .all(|p| access.member(p.node))
        {
            return Err("屏幕布局需要包含本机和当前网络的设备。".into());
        }
        if arrangement.placements().len() > 2 {
            let compatibility = futures_util::future::join_all(
                arrangement
                    .placements()
                    .iter()
                    .filter(|p| p.node != access.local)
                    .map(|p| describe_display(resources, p.node, true, false)),
            )
            .await;
            if compatibility.into_iter().any(|result| result.is_err()) {
                return Err("保存多设备布局前，请让布局内的设备上线并升级 MioCube。".into());
            }
        }
        let mut state = self.state.lock().unwrap();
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
            .checked_add(1)
            .ok_or("desktop arrangement revision exhausted")?;
        let settings = Settings {
            enabled: state.settings.enabled,
            layout: Some(SavedLayout {
                revision,
                author: access.local,
                arrangement,
            }),
        };
        self.save(&mut state, settings)?;
        if let Some(focus) = &state.focus {
            focus.cancel.cancel();
        }
        Ok(())
    }

    fn accept_layout(
        &self,
        peer: VerifyingKey,
        mut layout: SavedLayout,
    ) -> Result<(), ClientError> {
        let mut state = self.state.lock().unwrap();
        let access = state
            .access
            .as_ref()
            .filter(|access| member_pair(access, peer))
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
        if state
            .settings
            .layout
            .as_ref()
            .is_some_and(|current| current.version() >= layout.version())
        {
            return Ok(());
        }
        let settings = Settings {
            enabled: state.settings.enabled,
            layout: Some(layout),
        };
        self.save(&mut state, settings)?;
        if let Some(focus) = &state.focus {
            focus.cancel.cancel();
        }
        Ok(())
    }

    #[cfg(windows)]
    async fn maintain_layout(
        self: Arc<Self>,
        runtime: std::sync::Weak<crate::native_client::NativeClientRuntime>,
    ) {
        let mut tick = tokio::time::interval(Duration::from_secs(3));
        let mut layout_version = None;
        let mut arranged = BTreeSet::new();
        let mut policy_version = None;
        let mut synchronized = BTreeSet::new();
        loop {
            tokio::select! {
                _ = self.stop.cancelled() => return,
                _ = tick.tick() => {},
            }
            let context = {
                let mut state = self.state.lock().unwrap();
                // Only the request to claim a release is time-bounded. File hashing
                // and delivery run separately after that request takes the source.
                state.released.retain(|_, f| f.held_or_recent());
                state.access.as_ref().and_then(|access| {
                    if !access.member(access.local) {
                        return None;
                    }
                    let layout = state.settings.layout.as_ref()?.clone();
                    let peers: Vec<_> = layout
                        .arrangement
                        .placements()
                        .iter()
                        .map(|p| p.node)
                        .filter(|peer| member_pair(access, *peer))
                        .collect();
                    let policy = (
                        access
                            .ledger
                            .declaration(access.local, SERVICE)
                            .map(|value| value.revision),
                        access.ledger.rule(access.local, SERVICE).revision,
                    );
                    Some((access.local, layout, peers, policy))
                })
            };
            let Some((local, layout, peers, policy)) = context else {
                continue;
            };
            if layout_version != Some(layout.version()) {
                layout_version = Some(layout.version());
                arranged.clear();
                synchronized.clear();
            }
            if policy_version != Some(policy) {
                policy_version = Some(policy);
                synchronized.clear();
            }
            for peer in peers {
                let Some(runtime) = runtime.upgrade() else {
                    return;
                };
                if layout.author == local && !arranged.contains(&peer) {
                    let deliver = async {
                        let mut session = connect(&runtime.resources, peer).await?;
                        session
                            .write_control(&Request::Arrange(layout.clone()))
                            .await?;
                        Ok::<_, ClientError>(matches!(
                            session.read_control().await?,
                            Reply::Arranged
                        ))
                    };
                    tokio::select! {
                        _ = self.stop.cancelled() => return,
                        delivered = tokio::time::timeout(Duration::from_secs(4), deliver) => {
                            if matches!(delivered, Ok(Ok(true))) {
                                arranged.insert(peer);
                            }
                        }
                    }
                }
                if !synchronized.contains(&peer)
                    && let Ok(address) = member_address(peer)
                {
                    let sync = runtime
                        .sync_full_services(address, crate::resources::ContactClass::Background);
                    tokio::select! {
                        _ = self.stop.cancelled() => return,
                        synced = sync => {
                            if synced.is_ok() {
                                synchronized.insert(peer);
                            }
                        }
                    }
                }
            }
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
                _ = self.stop.cancelled() => return,
                event = captured.recv() => event,
            };
            let (cursor, delta, held, source) = match event {
                Capture::Motion {
                    cursor,
                    delta,
                    left_held,
                } => (cursor, delta, left_held, None),
                Capture::FileDrag {
                    cursor,
                    delta,
                    paths,
                    live,
                } => (cursor, delta, true, Some((paths, live))),
                Capture::Event { .. } => continue,
            };
            let context = {
                let state = self.state.lock().unwrap();
                if !state.settings.enabled || state.focus.is_some() {
                    continue;
                }
                state
                    .host
                    .clone()
                    .zip(state.settings.layout.clone())
                    .zip(state.access.as_ref().map(|access| access.local))
            };
            let Some(((host, layout), local)) = context else {
                continue;
            };
            let monitors = host.monitor_snapshot();
            let Some((edge, _, _)) = leaving_edge(&monitors, cursor, delta) else {
                continue;
            };
            if leaving_edge(&monitors, cursor, edge.outward(2)).is_none() {
                continue;
            }
            let approach = Approach {
                desktop: local,
                edge,
                point: cursor,
                monitors: monitors.to_vec(),
            };
            if held && source.is_none() {
                let state = self.state.lock().unwrap();
                if state.access.as_ref().is_some_and(|access| {
                    neighbours(&layout.arrangement, &approach).any(|peer| {
                        permitted(access, peer, Direction::Outgoing) && access.can_send(peer)
                    })
                }) {
                    host.arm_drag_edge(cursor, delta);
                }
                continue;
            }
            let target = match select_neighbour(&resources, &layout.arrangement, &approach).await {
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
                    .is_some_and(|access| access.can_send(target))
            {
                self.report_handoff(target, DesktopInputIssue::PermissionDenied);
                continue;
            }
            let file = if let Some((paths, live)) = source {
                let Ok(file) = OwnedFileSelection::open(paths).await else {
                    continue;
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
                    if let Err(error) = lease.control(&resources, approach, &captured, file).await {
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

    fn receive_drop(
        self: &Arc<Self>,
        peer: VerifyingKey,
        selection: DragSelection,
        directory: PathBuf,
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
        let resources = runtime.resources.clone();
        let owner = Arc::downgrade(self);
        let (done, result) = tokio::sync::oneshot::channel();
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
            let outcome = tokio::select! {
                _ = binding.cancelled() => Err("file receive cancelled".to_string()),
                result = job => result.map_err(|error| error.to_string()),
            };
            if let Err(error) = &outcome
                && let Some(owner) = owner.upgrade()
            {
                owner.state.lock().unwrap().drop_error = Some(error.clone());
            }
            let _ = done.send(outcome);
        }));
        Ok(result)
    }

    pub(crate) async fn receive(
        self: &Arc<Self>,
        transport: ServiceTransport,
    ) -> Result<(), ClientError> {
        if !transport.is_member() {
            return Err("desktop input requires a member stream".into());
        }
        let peer = VerifyingKey::from_bytes(transport.remote_id().as_bytes())?;
        let mut stream = transport.stream(false).await?;
        let request = tokio::time::timeout(Duration::from_secs(4), stream.read_control()).await??;
        let response = match request {
            Request::TakeDroppedFile { id } => {
                let selection = {
                    let mut state = self.state.lock().unwrap();
                    if state.released.get(&id).is_some_and(|f| f.peer == peer) {
                        state.released.remove(&id).zip(state.runtime.upgrade())
                    } else {
                        None
                    }
                };
                if let Some((source, runtime)) = selection {
                    let address = member_address(peer)?;
                    let group =
                        crate::native_client::allocate_service_handle(&runtime.service_handles)?;
                    let reply = runtime.files.submit_drop(
                        runtime.resources.clone(),
                        address,
                        group,
                        source.files,
                    );
                    drop(runtime);
                    Reply::DropFinished(match reply {
                        Ok(done) => done.wait().await,
                        Err(error) => Err(error),
                    })
                } else {
                    Reply::Rejected
                }
            }
            Request::HoldDroppedFile { id } => {
                let holder = Arc::new(());
                {
                    let mut state = self.state.lock().unwrap();
                    let selection = state
                        .released
                        .get_mut(&id)
                        .filter(|source| source.peer == peer && source.holder.strong_count() == 0)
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
            Request::Arrange(layout) => {
                if !self.capability().0 || self.accept_layout(peer, layout).is_err() {
                    Reply::Rejected
                } else {
                    Reply::Arranged
                }
            }
            Request::Enter {
                gesture,
                edge,
                position,
                file,
                geometry,
            } => {
                let selection = file.map(|file| DragSelection { items: vec![file] });
                return self
                    .enter(peer, stream, gesture, (edge, position), geometry, selection)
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
                return self
                    .enter(
                        peer,
                        stream,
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
        mut stream: DataStream,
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
                let result = lease
                    .receive(
                        stream,
                        gesture,
                        landing,
                        geometry.map(|entry| entry.approach),
                        selection,
                    )
                    .await;
                if let Err(error) = &result {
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
const SELECTION_METADATA_LIMIT: usize = 1024 * 1024;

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

#[cfg(windows)]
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
        let bytes = serde_json::to_vec(selection)?;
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

fn member_pair(access: &ServiceAccess, peer: VerifyingKey) -> bool {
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
    let address = member_address(peer)?;
    let stream = resources
        .connect_service(address, MemberService::DesktopInput)
        .await?;
    if !stream.is_member() {
        return Err("desktop input requires a member stream".into());
    }
    Ok(stream.stream(true).await?)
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

#[cfg(windows)]
async fn select_neighbour(
    resources: &ResourceEndpoint,
    layout: &Arrangement,
    approach: &Approach,
) -> Result<Option<VerifyingKey>, (VerifyingKey, DesktopInputIssue)> {
    let candidates: Vec<_> = neighbours(layout, approach).collect();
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
    let mut covering = displays
        .into_iter()
        .filter_map(|(peer, monitors)| approach.project(layout, peer, monitors?).map(|_| peer));
    let first = covering.next();
    if let Some(second) = covering.next() {
        return Err((second, DesktopInputIssue::AmbiguousEdge));
    }
    Ok(first)
}

#[cfg(windows)]
struct PreparedFocus {
    send: DataWriter,
    recv: DataReader,
    focus: u64,
    arrangement: Arrangement,
    modern: bool,
}

#[cfg(windows)]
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
    let mut stream = connect(resources, peer).await?;
    let exchange = async {
        write_entry(
            &mut stream,
            gesture,
            edge,
            legacy.map(|crossing| crossing.position),
            Some(EntryGeometry {
                layout: layout.version(),
                approach: approach.clone(),
            }),
            selection,
        )
        .await?;
        match stream.read_control().await? {
            Reply::Accepted {
                gesture: confirmed,
                focus,
                monitors,
            } if confirmed == gesture => Ok::<_, ClientError>((focus, monitors)),
            Reply::Declined(issue) => Err(issue.into()),
            _ => Err(Unavailable.into()),
        }
    };
    let (focus, monitors) = tokio::time::timeout(FOCUS_TIMEOUT, exchange).await??;
    let modern = monitors.is_some();
    let arrangement = match monitors {
        Some(monitors) => approach
            .project(&layout.arrangement, peer, monitors)
            .ok_or(NoSharedEdge)?,
        None if legacy.is_some() => layout.arrangement.clone(),
        None => return Err(DisplayChanged.into()),
    };
    let (mut send, mut recv) = stream.split();
    write(&mut send, &Event::Begin { focus }, cancel).await?;
    if !matches!(
        tokio::time::timeout(FOCUS_TIMEOUT, read(&mut recv)).await??,
        Event::Ready { focus: ready } if ready == focus
    ) {
        return Err(Unavailable.into());
    }
    Ok(PreparedFocus {
        send,
        recv,
        focus,
        arrangement,
        modern,
    })
}

#[cfg(windows)]
struct NextFocus {
    peer: VerifyingKey,
    arrangement: Arrangement,
    pending: Option<PreparedFocus>,
}

#[cfg(windows)]
async fn prepare_next_focus(
    resources: &ResourceEndpoint,
    owner: &NativeDesktopInput,
    host: &dyn DesktopHost,
    local: VerifyingKey,
    gesture: u64,
    layout: SavedLayout,
    approach: Approach,
    cancel: CancellationToken,
) -> Result<Option<NextFocus>, (VerifyingKey, DesktopInputIssue)> {
    use DesktopInputIssue::*;
    let Some(peer) = select_neighbour(resources, &layout.arrangement, &approach).await? else {
        return Ok(None);
    };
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
    if !owner
        .state
        .lock()
        .unwrap()
        .access
        .as_ref()
        .is_some_and(|access| permitted(access, peer, Direction::Outgoing))
    {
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

#[cfg(windows)]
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
    generation: u64,
    local: VerifyingKey,
    peer: VerifyingKey,
    direction: Direction,
    cancel: CancellationToken,
    layout: SavedLayout,
    arrangement: Arrangement,
    keys: BTreeSet<PhysicalKey>,
    buttons: BTreeSet<Button>,
}

impl Lease {
    fn establish(&self, at: Option<Point>, _drag: bool) -> Result<(), ClientError> {
        let mut state = self.owner.state.lock().unwrap();
        if self.cancel.is_cancelled() || !self.host.interactive() {
            return Err(DesktopInputIssue::Unavailable.into());
        }
        if let Some(at) = at {
            if !self
                .host
                .receive_route(self.generation, self.cancel.clone())
            {
                return Err(DesktopInputIssue::Busy.into());
            }
            self.host.place(at)?;
        } else {
            #[cfg(windows)]
            if !self.host.route(self.generation, self.cancel.clone(), _drag) {
                return Err(DesktopInputIssue::Busy.into());
            }
        }
        state
            .focus
            .as_mut()
            .expect("focus owned by lease")
            .established = true;
        state.handoff_issue = None;
        Ok(())
    }

    #[cfg(windows)]
    async fn control(
        mut self,
        resources: &ResourceEndpoint,
        mut approach: Approach,
        captured: &CaptureQueue,
        mut file: Option<(OwnedFileSelection, CancellationToken)>,
    ) -> Result<(), ClientError> {
        let descriptor = file
            .as_ref()
            .map(|(file, _)| file.drag_descriptor())
            .transpose()?;
        let Some(point) = self.current_edge(&approach)? else {
            return Ok(());
        };
        approach.point = point;
        let prepared = {
            let prepare = prepare_focus(
                resources,
                self.peer,
                self.generation,
                &self.layout,
                approach.clone(),
                descriptor.as_ref(),
                &self.cancel,
            );
            tokio::pin!(prepare);
            let mut check_edge = tokio::time::interval(GRANT_INTERVAL);
            check_edge.tick().await;
            loop {
                tokio::select! {
                    biased;
                    _ = self.cancel.cancelled() => return Ok(()),
                    _ = check_edge.tick() => {
                        if self.current_edge(&approach)?.is_none()
                            || file.as_ref().is_some_and(|(_, live)| live.is_cancelled())
                        {
                            return Ok(());
                        }
                    }
                    ready = &mut prepare => break ready?,
                }
            }
        };
        let PreparedFocus {
            mut send,
            mut recv,
            mut focus,
            arrangement,
            modern,
        } = prepared;
        let Some(point) = self.current_edge(&approach)? else {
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
        if file.as_ref().is_some_and(|(_, live)| live.is_cancelled()) {
            return Ok(());
        }
        self.establish(None, file.is_some())?;
        if modern {
            write(&mut send, &Event::Commit { focus, point }, &self.cancel).await?;
            if let Some(display) = arrangement.desktop(self.peer) {
                self.owner.remember_display(self.peer, &display.monitors);
            }
        }
        self.arrangement = arrangement;
        let mut sequence = 1;
        let mut paused = false;
        let mut snapshot_at = None;
        let mut grant = 0;
        let mut confirmed = Instant::now();
        let mut boundary: Option<Approach> = None;
        let owner = self.owner.clone();
        let host = self.host.clone();
        let start_switch = |edge: Approach| -> futures_util::future::BoxFuture<'_, _> {
            Box::pin(prepare_next_focus(
                resources,
                &owner,
                host.as_ref(),
                self.local,
                self.generation,
                self.layout.clone(),
                edge,
                self.cancel.clone(),
            ))
        };
        let mut switching = None;
        let mut requested = None;
        let can_switch = modern && self.layout.arrangement.placements().len() > 2 && file.is_none();
        loop {
            let next = tokio::select! {
                biased;
                _ = self.cancel.cancelled() => break,
                _ = tokio::time::sleep_until((confirmed + FOCUS_TIMEOUT).into()) => break,
                event = read(&mut recv) => {
                    let event = event?;
                    if let Event::Aborted { focus: aborted, issue } = event
                        && aborted == focus
                    {
                        return Err(issue.into());
                    }
                    if let Event::Grant { focus: target, grant: next, resync } = event
                        && target == focus && next > grant
                    {
                        let reply = if resync || paused || confirmed.elapsed() >= INPUT_FRESHNESS {
                            let (at, mut held) = self.host.held_input();
                            snapshot_at = Some(at);
                            held.dragging &= file.is_some();
                            if !held.dragging { file.take(); }
                            paused = false;
                            Event::Resume { focus, grant: next, sequence, held }
                        } else {
                            Event::Ack { focus, grant: next }
                        };
                        write(&mut send, &reply, &self.cancel).await?;
                        confirmed = Instant::now();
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
                        let _ = self.host.place(at);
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
                    let Some(point) = ask_yield(
                        &mut send, &mut recv, focus, next.peer, at.edge, monitors.clone(), &self.cancel,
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
                            if self.cancel.is_cancelled() || !state.access.as_ref().is_some_and(|access| {
                                permitted(access, next.peer, Direction::Outgoing)
                            }) {
                                return Ok(());
                            }
                            state.focus.as_mut().expect("outgoing desktop focus").peer = next.peer;
                            state.handoff_issue = None;
                        }
                        self.peer = next.peer;
                        self.arrangement = next.arrangement;
                        write(&mut pending.send, &Event::Commit { focus: pending.focus, point }, &self.cancel).await?;
                        (send, recv, focus) = (pending.send, pending.recv, pending.focus);
                        (sequence, paused, snapshot_at, grant, confirmed) = (1, false, None, 0, Instant::now());
                        boundary = None;
                        continue;
                    }
                    let landing = next.arrangement.landing(
                        self.local, self.peer, crossing.edge, crossing.position,
                    ).ok_or(DesktopInputIssue::NoSharedEdge)?;
                    host.place(landing)?;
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
                    if snapshot_at.is_some_and(|at| captured_at <= at) {
                        continue;
                    }
                    if paused
                        || captured_at.elapsed() >= INPUT_FRESHNESS
                        || confirmed.elapsed() >= INPUT_FRESHNESS
                    {
                        paused = true;
                        continue;
                    }
                    if matches!(
                        input,
                        Input::Key {
                            key: PhysicalKey {
                                page: 7,
                                usage: 0x29
                            },
                            down: true
                        }
                    ) {
                        file.take();
                    }
                    if matches!(
                        input,
                        Input::Button {
                            button: Button::Left,
                            down: false
                        }
                    ) && let Some((file, _)) = file.take()
                        && let Some(descriptor) = &descriptor
                    {
                        self.owner.state.lock().unwrap().released.insert(
                            descriptor.id().to_owned(),
                            ReleasedSelection {
                                peer: self.peer,
                                files: file,
                                released_at: Instant::now(),
                                holder: Default::default(),
                            },
                        );
                    }
                    write(
                        &mut send,
                        &Event::Ordered {
                            focus,
                            grant,
                            sequence,
                            input,
                        },
                        &self.cancel,
                    )
                    .await?;
                    sequence = sequence
                        .checked_add(1)
                        .ok_or("desktop input sequence exhausted")?;
                }
                _ => {}
            }
        }
        self.host.resume_local(self.generation);
        let _ = tokio::time::timeout(
            WRITE_BUDGET,
            send.write_chunk(&serde_json::to_vec(&Event::Leave { focus })?),
        )
        .await;
        Ok(())
    }

    #[cfg(windows)]
    fn current_edge(&self, approach: &Approach) -> Result<Option<Point>, ClientError> {
        let monitors = self.host.monitor_snapshot();
        if monitors.as_ref() != approach.monitors.as_slice() {
            return Err(DesktopInputIssue::DisplayChanged.into());
        }
        let at = self.host.cursor()?;
        Ok(leaving_edge(&monitors, at, approach.edge.outward(2))
            .and_then(|(edge, _, _)| (edge == approach.edge).then_some(at)))
    }

    async fn receive(
        mut self,
        mut stream: DataStream,
        gesture: u64,
        landing: Point,
        mut approach: Option<Approach>,
        file: Option<DragSelection>,
    ) -> Result<(), ClientError> {
        let focus = self.generation;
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
            })
            .await?;
        let (mut send, mut recv) = stream.split();
        let first = tokio::select! {
            _ = self.cancel.cancelled() => return Ok(()),
            received = tokio::time::timeout(FOCUS_TIMEOUT, read(&mut recv)) => received??,
        };
        if !matches!(first, Event::Begin { focus: started } if started == focus) {
            return Err("desktop input focus was not started".into());
        }
        let round_trip = sent_accept.elapsed();
        #[cfg(not(windows))]
        if file.is_some() {
            return Err("file drag requires a Windows desktop".into());
        }
        #[cfg(windows)]
        let mut drag = if let Some(file) = file {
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
            let hold_executor = executor.clone();
            let resources = runtime.resources.clone();
            let keep_id = selection.id().to_owned();
            let hold = Box::new(move || {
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
            });
            let save: crate::windows_file_drag::SaveDrop = Box::new(move |directory| {
                let _entered = executor.enter();
                owner
                    .upgrade()
                    .ok_or("node closed")?
                    .receive_drop(peer, selection, directory)
            });
            Some(
                crate::windows_file_drag::Incoming::prepare(
                    file,
                    self.cancel.clone(),
                    save,
                    hold,
                    FOCUS_TIMEOUT,
                )
                .await?,
            )
        } else {
            None
        };
        if let Some(approach) = &mut approach {
            write(&mut send, &Event::Ready { focus }, &self.cancel).await?;
            let commit = tokio::select! {
                _ = self.cancel.cancelled() => return Ok(()),
                event = tokio::time::timeout(FOCUS_TIMEOUT, read_event(&mut recv)) => event??,
            };
            let Some(Event::Commit {
                focus: committed,
                point,
            }) = commit
            else {
                return Ok(());
            };
            if committed != focus {
                return Ok(());
            }
            approach.point = point;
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
                self.establish(Some(landing), false)
            })();
            if let Err(error) = result {
                write(
                    &mut send,
                    &Event::Aborted {
                        focus,
                        issue: handoff_issue(&error),
                    },
                    &self.cancel,
                )
                .await?;
                send.finish()?;
                return Err(error);
            }
        } else {
            if self.host.monitors()?.as_slice() != monitors {
                return Err(DesktopInputIssue::DisplayChanged.into());
            }
            self.establish(Some(landing), false)?;
        }
        #[cfg(windows)]
        if let Some(drag) = &mut drag {
            drag.activate()?;
        }
        if approach.is_none() {
            write(&mut send, &Event::Ready { focus }, &self.cancel).await?;
        }
        let mut sequence = 1;
        let mut confirmed = Instant::now();
        let mut grants = InputGrants::new(confirmed, round_trip);
        let mut paused = false;
        let mut suppressed = HeldInput::default();
        let mut boundary: Option<Approach> = None;
        let mut tick =
            tokio::time::interval_at((confirmed + GRANT_INTERVAL).into(), GRANT_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let event = tokio::select! {
                biased;
                _ = self.cancel.cancelled() => break,
                _ = tokio::time::sleep_until((confirmed + FOCUS_TIMEOUT).into()) => break,
                _ = tick.tick() => {
                    let grant = grants.issue(Instant::now());
                    paused |= confirmed.elapsed() >= grants.valid_for;
                    write(&mut send, &Event::Grant { focus, grant, resync: paused }, &self.cancel).await?;
                    continue;
                }
                received = read(&mut recv) => received?,
            };
            match event {
                Event::Yield {
                    focus: leaving,
                    target,
                    edge,
                    monitors,
                } if can_switch && leaving == focus => {
                    let point = if boundary
                        .as_ref()
                        .is_some_and(|candidate| candidate.edge == edge)
                        && self.keys.is_empty()
                        && self.buttons.is_empty()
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
                    write(&mut send, &Event::Released { focus, point }, &self.cancel).await?;
                    if point.is_some() {
                        send.finish()?;
                        break;
                    }
                }
                Event::Resume {
                    focus: target,
                    grant,
                    sequence: next,
                    held,
                } if target == focus => {
                    if next < sequence || !grants.fresh(grant, Instant::now()) {
                        continue;
                    }
                    for release in held.releases(&self.keys, &self.buttons) {
                        self.inject(release)?;
                    }
                    #[cfg(windows)]
                    if !held.dragging {
                        drag.take();
                    }
                    suppressed.keys = held.keys.difference(&self.keys).copied().collect();
                    suppressed.buttons = held.buttons.difference(&self.buttons).copied().collect();
                    confirmed = Instant::now();
                    sequence = next;
                    paused = false;
                }
                Event::Ack {
                    focus: target,
                    grant,
                } if target == focus => {
                    if !paused && grants.fresh(grant, Instant::now()) {
                        confirmed = Instant::now();
                    }
                }
                Event::Ordered {
                    focus: target,
                    grant,
                    sequence: received,
                    input,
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
                    if suppressed.suppress(input) {
                        continue;
                    }
                    #[cfg(windows)]
                    if let Some(incoming) = &mut drag {
                        match input {
                            Input::Button {
                                button: Button::Left,
                                down: false,
                            } => {
                                let result = self
                                    .host
                                    .cursor()
                                    .map_err(ClientError::from)
                                    .and_then(|at| incoming.release(at));
                                self.owner.state.lock().unwrap().drop_error =
                                    result.err().map(|e| e.to_string());
                                drag.take();
                                continue;
                            }
                            Input::Key {
                                key:
                                    PhysicalKey {
                                        page: 7,
                                        usage: 0x29,
                                    },
                                down: true,
                            } => {
                                drag.take();
                                continue;
                            }
                            _ => {}
                        }
                    }
                    if let Input::Motion(delta) = input {
                        let cursor = self.host.cursor()?;
                        let monitors = &self
                            .arrangement
                            .desktop(self.local)
                            .ok_or(DesktopInputIssue::LayoutChanged)?
                            .monitors;
                        let attempted =
                            leaving_edge(monitors, cursor, delta).map(|(edge, _, _)| edge);
                        self.move_pointer(cursor, delta)?;
                        #[cfg(windows)]
                        let dragging_file = drag.is_some();
                        #[cfg(not(windows))]
                        let dragging_file = false;
                        let can_cross = dragging_file
                            || (self.buttons.is_empty() && suppressed.buttons.is_empty());
                        if let Some(edge) = attempted
                            && can_cross
                            && !can_switch
                            && let Some(crossing) = self.arrangement.crossing(
                                self.local,
                                self.host.cursor()?,
                                edge.outward(2),
                            )
                            && crossing.target == self.peer
                        {
                            self.release();
                            write(
                                &mut send,
                                &Event::Edge {
                                    focus,
                                    edge: crossing.edge,
                                    position: crossing.position,
                                },
                                &self.cancel,
                            )
                            .await?;
                            break;
                        }
                        if can_switch {
                            let at = self.host.cursor()?;
                            let current = attempted
                                .or_else(|| boundary.as_ref().map(|previous| previous.edge))
                                .filter(|edge| {
                                    can_cross
                                        && self.keys.is_empty()
                                        && suppressed.keys.is_empty()
                                        && leaving_edge(monitors, at, edge.outward(2)).is_some()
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
                                    &self.cancel,
                                )
                                .await?;
                                boundary = current;
                            }
                        }
                    } else {
                        self.inject(input)?;
                        if can_switch
                            && (!self.keys.is_empty() || !self.buttons.is_empty())
                            && boundary.take().is_some()
                        {
                            write(
                                &mut send,
                                &Event::Boundary {
                                    focus,
                                    approach: None,
                                },
                                &self.cancel,
                            )
                            .await?;
                        }
                    }
                }
                Event::Leave { focus: target } if target == focus => break,
                _ => return Err("invalid desktop input focus event".into()),
            }
        }
        Ok(())
    }

    fn move_pointer(&self, cursor: Point, delta: Point) -> Result<(), ClientError> {
        let _state = self.owner.state.lock().unwrap();
        if self.cancel.is_cancelled() {
            return Err("desktop control ended".into());
        }
        let monitors = &self
            .arrangement
            .desktop(self.local)
            .expect("active local placement")
            .monitors;
        let next = cursor.translated(delta);
        let at = if monitors.iter().any(|screen| screen.contains(next)) {
            next
        } else {
            monitors
                .iter()
                .find(|screen| screen.contains(cursor))
                .ok_or(DesktopInputIssue::DisplayChanged)?
                .clamp(next)
        };
        Ok(self.host.place(at)?)
    }

    fn inject(&mut self, input: Input) -> Result<(), ClientError> {
        let _state = self.owner.state.lock().unwrap();
        if self.cancel.is_cancelled() {
            return Err("desktop control ended".into());
        }
        match input {
            Input::Key { key, down: false } if !self.keys.contains(&key) => return Ok(()),
            Input::Button {
                button,
                down: false,
            } if !self.buttons.contains(&button) => return Ok(()),
            _ => {}
        }
        self.host.inject(input)?;
        match input {
            Input::Key { key, down: true } => {
                self.keys.insert(key);
            }
            Input::Key { key, down: false } => {
                self.keys.remove(&key);
            }
            Input::Button { button, down: true } => {
                self.buttons.insert(button);
            }
            Input::Button {
                button,
                down: false,
            } => {
                self.buttons.remove(&button);
            }
            Input::Motion(_) | Input::Wheel { .. } => {}
        }
        Ok(())
    }

    fn release(&mut self) {
        for button in std::mem::take(&mut self.buttons) {
            self.host.release(Input::Button {
                button,
                down: false,
            });
        }
        for key in std::mem::take(&mut self.keys) {
            self.host.release(Input::Key { key, down: false });
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.host.resume_local(self.generation);
        if self.direction == Direction::Incoming {
            self.release();
        }
        let mut state = self.owner.state.lock().unwrap();
        if state
            .focus
            .as_ref()
            .is_some_and(|focus| focus.generation == self.generation)
        {
            state.focus = None;
        }
    }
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
    #[cfg(windows)]
    pub async fn install_desktop_input(&self) -> Result<(), ClientError> {
        let runtime = self.runtime();
        runtime.require_ready()?;
        runtime.desktop_input.install(&runtime)?;
        let node = runtime.node.lock().await;
        let mut service = runtime.services.lock().await;
        service
            .declare_desktop_input(&node, &runtime.files, runtime.desktop_input.capability())
            .await
    }

    pub fn desktop_input_status(&self) -> DesktopInputStatus {
        self.runtime().desktop_input.status()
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
    ) -> Result<(), ClientError> {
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
        let node = runtime.node.lock().await;
        let mut service = runtime.services.lock().await;
        let access = service.access_shared(&node)?;
        if !access.member(access.local) {
            return Err("desktop input requires membership".into());
        }
        runtime.desktop_input.set_enabled(enabled)?;
        service
            .declare_desktop_input(&node, &runtime.files, runtime.desktop_input.capability())
            .await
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
        let runtime = self.runtime();
        runtime.require_ready()?;
        let node = runtime.node.lock().await;
        let mut services = runtime.services.lock().await;
        let access = services.access_shared(&node)?;
        if !member_pair(&access, peer) {
            return Err("desktop input permission requires a current member".into());
        }
        let mut current = access.ledger.rule(access.local, SERVICE);
        current.rule.guests = false;
        if allowed {
            current.rule.denied.remove(&peer);
            if !current.rule.members {
                current.rule.allowed.insert(peer);
            }
        } else {
            current.rule.denied.insert(peer);
        }
        services
            .apply(
                &node,
                &runtime.files,
                crate::service_policy::ServiceAction::SetRule {
                    provider: access.local,
                    service: SERVICE,
                    previous: current.revision,
                    rule: current.rule,
                },
            )
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod drop_tests;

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
#[cfg(windows)]
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[cfg(windows)]
use crate::desktop_input::Crossing;
use crate::{
    data_stream::{DataReader, DataStream, DataWriter},
    desktop_input::{
        Arrangement, Button, Edge, EdgePosition, Input, PhysicalKey, Placement, Point, Rect,
        valid_monitors,
    },
    member_service::MemberService,
    native_client::{ClientError, NativeClient},
    native_file_transfer::{DragFile, DragSelection, OwnedFileSelection},
    native_member_services::ServiceTransport,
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
    pub controlling: Option<VerifyingKey>,
    pub controlled_by: Option<VerifyingKey>,
    pub permitted_members: BTreeSet<VerifyingKey>,
}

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

#[derive(Serialize, Deserialize)]
enum Request {
    Describe,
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
        position: EdgePosition,
        #[serde(default)]
        file: Option<DragFile>,
    },
    EnterSelection {
        gesture: u64,
        edge: Edge,
        position: EdgePosition,
        metadata_bytes: usize,
    },
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Holding,
    Monitors(Vec<Rect>),
    Arranged,
    DropFinished(Result<crate::file_transfer::FileReceipt, crate::file_transfer::FileError>),
    Accepted { gesture: u64, focus: u64 },
    Rejected,
}

#[derive(Serialize, Deserialize)]
enum Event {
    Begin {
        focus: u64,
    },
    Ready {
        focus: u64,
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

#[cfg(windows)]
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

pub(crate) trait DesktopHost: Send + Sync {
    fn interactive(&self) -> bool;
    fn monitors(&self) -> io::Result<Vec<Rect>>;
    #[cfg(windows)]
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
        let (send, receive) = mpsc::channel(256);
        let host = crate::windows_desktop_input::WindowsInput::start(send)?;
        host.capture(state.settings.enabled);
        state.runtime = Arc::downgrade(runtime);
        state.host = Some(Arc::new(host));
        self.tasks.lock().unwrap().extend([
            tokio::spawn(Arc::clone(self).capture_loop(runtime.resources.clone(), receive)),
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

    fn reserve(self: &Arc<Self>, peer: VerifyingKey, direction: Direction) -> Option<Lease> {
        let mut state = self.state.lock().unwrap();
        let host = state.host.clone().filter(|host| host.interactive())?;
        let access = state.access.as_ref()?;
        if !state.settings.enabled
            || state.focus.is_some()
            || !desktop_declared(access, access.local)
            || !permitted(access, peer, direction)
        {
            return None;
        }
        let layout = &state.settings.layout.as_ref()?.arrangement;
        let local = layout.desktop(access.local)?;
        if layout.desktop(peer).is_none() || host.monitors().ok()? != local.monitors {
            return None;
        }
        let arrangement = layout.clone();
        let local = access.local;
        let generation = state.next_generation;
        state.next_generation = generation.checked_add(1)?;
        let cancel = self.stop.child_token();
        state.focus = Some(Focus {
            generation,
            peer,
            direction,
            established: false,
            cancel: cancel.clone(),
        });
        Some(Lease {
            owner: self.clone(),
            host,
            generation,
            local,
            peer,
            direction,
            cancel,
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
        let mut stream = connect(resources, peer).await?;
        stream.write_control(&Request::Describe).await?;
        let Reply::Monitors(monitors) = stream.read_control().await? else {
            return Err("the selected desktop could not describe its displays".into());
        };
        if !valid_monitors(&monitors) {
            return Err("the selected desktop has invalid display geometry".into());
        }
        let local = Placement {
            node: access.local,
            offset: Point::default(),
            monitors: host.monitors()?,
        };
        let remote = Placement::beside(peer, monitors, &local, edge, offset)
            .ok_or("invalid display offset")?;
        let arrangement = Arrangement::new(vec![local, remote])?;
        let mut state = self.state.lock().unwrap();
        let access = state
            .access
            .as_ref()
            .filter(|access| member_pair(access, peer))
            .ok_or("desktop membership changed")?;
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
        mut captured: mpsc::Receiver<Capture>,
    ) {
        loop {
            let event = tokio::select! {
                _ = self.stop.cancelled() => return,
                event = captured.recv() => event,
            };
            let Some(event) = event else { return };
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
            let crossing = {
                let state = self.state.lock().unwrap();
                if !state.settings.enabled || state.focus.is_some() {
                    continue;
                }
                let Some(access) = state.access.as_ref() else {
                    continue;
                };
                let Some(crossing) = state
                    .settings
                    .layout
                    .as_ref()
                    .and_then(|l| l.arrangement.crossing(access.local, cursor, delta))
                else {
                    continue;
                };
                if held {
                    if !permitted(access, crossing.target, Direction::Outgoing)
                        || !access.can_send(crossing.target)
                    {
                        continue;
                    }
                    if source.is_none() {
                        if let Some(host) = &state.host {
                            host.arm_drag_edge(cursor, delta);
                        }
                        continue;
                    }
                }
                crossing
            };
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
            if let Some(lease) = self.reserve(crossing.target, Direction::Outgoing) {
                if let Err(error) = lease
                    .control(&resources, crossing, &mut captured, file)
                    .await
                {
                    eprintln!(
                        "desktop input handoff to {} failed: {error}",
                        crossing.target
                    );
                }
                // Events queued before a denied or ended crossing cannot start a new one.
                while captured.try_recv().is_ok() {}
            }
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
            Request::Describe => match self.host_and_access() {
                Ok((host, access)) if member_pair(&access, peer) => {
                    Reply::Monitors(host.monitors()?)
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
            } => {
                let selection = file.map(|file| DragSelection { items: vec![file] });
                return self
                    .enter(peer, stream, gesture, edge, position, selection)
                    .await;
            }
            Request::EnterSelection {
                gesture,
                edge,
                position,
                metadata_bytes,
            } => {
                let selection = tokio::time::timeout(
                    FOCUS_TIMEOUT,
                    read_selection(&mut stream, metadata_bytes),
                )
                .await??;
                return self
                    .enter(peer, stream, gesture, edge, position, Some(selection))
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
        edge: Edge,
        position: EdgePosition,
        selection: Option<DragSelection>,
    ) -> Result<(), ClientError> {
        if selection
            .as_ref()
            .is_some_and(|selection| !selection.valid())
        {
            return Err("invalid dragged selection".into());
        }
        if let Some(lease) = self.reserve(peer, Direction::Incoming)
            && let Some(landing) = lease.arrangement.landing(lease.local, peer, edge, position)
        {
            return lease.receive(stream, gesture, landing, selection).await;
        }
        stream.write_control(&Reply::Rejected).await?;
        stream.finish()?;
        Ok(())
    }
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
    crossing: Crossing,
    selection: Option<&DragSelection>,
) -> Result<(), ClientError> {
    let edge = crossing.edge;
    let position = crossing.position;
    let single = selection.and_then(|files| match files.items.as_slice() {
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

struct Lease {
    owner: Arc<NativeDesktopInput>,
    host: Arc<dyn DesktopHost>,
    generation: u64,
    local: VerifyingKey,
    peer: VerifyingKey,
    direction: Direction,
    cancel: CancellationToken,
    arrangement: Arrangement,
    keys: BTreeSet<PhysicalKey>,
    buttons: BTreeSet<Button>,
}

impl Lease {
    fn establish(&self, at: Option<Point>, _drag: bool) -> Result<(), ClientError> {
        let mut state = self.owner.state.lock().unwrap();
        if self.cancel.is_cancelled() || !self.host.interactive() {
            return Err("desktop control is unavailable".into());
        }
        if let Some(at) = at {
            if !self
                .host
                .receive_route(self.generation, self.cancel.clone())
            {
                return Err("desktop is releasing prior input".into());
            }
            self.host.place(at)?;
        } else {
            #[cfg(windows)]
            if !self.host.route(self.generation, self.cancel.clone(), _drag) {
                return Err("physical input is no longer ready to cross".into());
            }
        }
        state
            .focus
            .as_mut()
            .expect("focus owned by lease")
            .established = true;
        Ok(())
    }

    #[cfg(windows)]
    async fn control(
        self,
        resources: &ResourceEndpoint,
        crossing: Crossing,
        captured: &mut mpsc::Receiver<Capture>,
        mut file: Option<(OwnedFileSelection, CancellationToken)>,
    ) -> Result<(), ClientError> {
        let descriptor = file
            .as_ref()
            .map(|(file, _)| file.drag_descriptor())
            .transpose()?;
        // Contact uses the ordinary member connection budget. Do not consume
        // the input handshake deadline waiting for a cold relay connection.
        let contact = connect(resources, self.peer);
        tokio::pin!(contact);
        let mut check_edge = tokio::time::interval(GRANT_INTERVAL);
        check_edge.tick().await;
        let mut stream = loop {
            tokio::select! {
                _ = self.cancel.cancelled() => return Ok(()),
                connected = &mut contact => break connected?,
                _ = check_edge.tick() => {
                    if !self.still_at_edge(crossing)?
                        || file.as_ref().is_some_and(|(_, live)| live.is_cancelled())
                    {
                        return Ok(());
                    }
                }
            }
        };
        if !self.still_at_edge(crossing)? {
            return Ok(());
        }
        let request = async {
            write_entry(&mut stream, self.generation, crossing, descriptor.as_ref()).await?;
            if let Reply::Accepted { gesture, focus } = stream.read_control().await?
                && gesture == self.generation
            {
                return Ok((stream, focus));
            }
            Err::<_, ClientError>("desktop control was declined".into())
        };
        let (stream, focus) = tokio::select! {
            _ = self.cancel.cancelled() => return Ok(()),
            incoming = tokio::time::timeout(FOCUS_TIMEOUT, request) => incoming??,
        };
        if !self.still_at_edge(crossing)? {
            return Ok(());
        }
        let (mut send, mut recv) = stream.split();
        write(&mut send, &Event::Begin { focus }, &self.cancel).await?;
        let ready = tokio::select! {
            _ = self.cancel.cancelled() => return Ok(()),
            received = tokio::time::timeout(FOCUS_TIMEOUT, read(&mut recv)) => received??,
        };
        if !matches!(ready, Event::Ready { focus: accepted } if accepted == focus)
            || !self.still_at_edge(crossing)?
        {
            return Ok(());
        }
        while captured.try_recv().is_ok() {}
        if file.as_ref().is_some_and(|(_, live)| live.is_cancelled()) {
            return Ok(());
        }
        self.establish(None, file.is_some())?;
        let mut sequence = 1;
        let mut paused = false;
        let mut snapshot_at = None;
        let mut grant = 0;
        let mut confirmed = Instant::now();
        loop {
            let next = tokio::select! {
                biased;
                _ = self.cancel.cancelled() => break,
                _ = tokio::time::sleep_until((confirmed + FOCUS_TIMEOUT).into()) => break,
                event = read(&mut recv) => {
                    let event = event?;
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
                    if let Event::Edge { focus: returning, edge, position } = event
                        && returning == focus
                        && let Some(at) = self.arrangement.landing(self.local, self.peer, edge, position)
                    {
                        let _ = self.host.place(at);
                    }
                    break;
                }
                event = captured.recv() => event,
            };
            match next {
                Some(Capture::Event {
                    generation,
                    captured_at,
                    input,
                }) if generation == self.generation => {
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
                Some(_) => {}
                None => break,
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
    fn still_at_edge(&self, crossing: Crossing) -> io::Result<bool> {
        let at = self.host.cursor()?;
        Ok(self
            .arrangement
            .crossing(self.local, at, crossing.edge.opposite().outward(2))
            .is_some_and(|at| at.target == self.peer && at.edge == crossing.edge))
    }

    async fn receive(
        mut self,
        mut stream: DataStream,
        gesture: u64,
        landing: Point,
        file: Option<DragSelection>,
    ) -> Result<(), ClientError> {
        let focus = self.generation;
        let sent_accept = Instant::now();
        stream
            .write_control(&Reply::Accepted { gesture, focus })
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
        self.establish(Some(landing), false)?;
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
            Some(crate::windows_file_drag::Incoming::start(
                file,
                self.cancel.clone(),
                save,
                hold,
            )?)
        } else {
            None
        };
        write(&mut send, &Event::Ready { focus }, &self.cancel).await?;
        let mut cursor = landing;
        let mut sequence = 1;
        let mut confirmed = Instant::now();
        let mut grants = InputGrants::new(confirmed, round_trip);
        let mut paused = false;
        let mut suppressed = HeldInput::default();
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
                                let result = incoming.release(cursor);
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
                        if let Some(crossing) = self.arrangement.crossing(self.local, cursor, delta)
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
                        cursor = self.move_pointer(cursor, delta)?;
                    } else {
                        self.inject(input)?;
                    }
                }
                Event::Leave { focus: target } if target == focus => break,
                _ => return Err("invalid desktop input focus event".into()),
            }
        }
        Ok(())
    }

    fn move_pointer(&self, cursor: Point, delta: Point) -> Result<Point, ClientError> {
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
                .expect("cursor was placed inside the desktop")
                .clamp(next)
        };
        self.host.place(at)?;
        Ok(at)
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
        self.owner.state.lock().unwrap().focus = None;
    }
}

async fn read(recv: &mut DataReader) -> Result<Event, ClientError> {
    let bytes = recv
        .read_chunk_without_timeout()
        .await?
        .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?;
    // A resume record can include the pressed physical keyboard and mouse set.
    if bytes.len() > 8192 {
        return Err("desktop input event too large".into());
    }
    Ok(serde_json::from_slice(&bytes)?)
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

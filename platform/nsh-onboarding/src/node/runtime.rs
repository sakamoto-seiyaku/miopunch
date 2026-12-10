//! Native node, IPC and worker loop.
#[cfg(windows)]
use super::ActiveClient;
use super::{
    Action, Device, PendingRequest, RuntimeMode, Snapshot, Stage, Worker, WorkerOptions,
    configured_worker_options,
};

use miocube_types::{
    MemberAccess,
    host_ipc::{ServiceNodeStage, ServiceUiSnapshot, UserControlRequest, UserControlResponse},
};
#[cfg(any(windows, test))]
use miopunch_native_probe::native_client::OwnedFileSelection;
#[cfg(test)]
use miopunch_native_probe::windows_service::config::ServiceConfig;
use miopunch_native_probe::{
    admission_progress::ApplicationProgress,
    client_host::HostLease,
    invitation_pairing::PairingInfo,
    manual_admission::{AdmissionRequest, AdmissionStage},
    native_client::{ClientError, ClientInvitation, DeviceAlias, NativeClient},
    native_pairing::NativePairing,
    windows_service::{ipc::IpcError, user_bridge::UserControlClient},
};
use std::{
    future::{Future, pending},
    net::Ipv4Addr,
    path::PathBuf,
    pin::Pin,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
#[cfg(any(windows, test))]
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::mpsc::unbounded_channel;

use crate::diagnostics;

impl Worker {
    #[cfg(windows)]
    pub(crate) fn force_release_desktop_input(&self) -> Option<crate::desktop_input::ViewState> {
        // Reclaim must not wait behind a layout save or another network action.
        let (service_control, runtime) = {
            let active = self.active_client.lock().unwrap();
            // The close path takes this same lock before consuming the native client.
            if let Some(client) = active.client.upgrade() {
                client.force_release_desktop_input();
                let mut snapshot = self.state.lock().unwrap();
                snapshot.desktop_input.refresh_status(&client);
                return Some(snapshot.desktop_input.clone());
            }
            (active.service_control.clone(), active.runtime.clone())
        };
        if let (Some(control), Some(handle)) = (service_control, runtime) {
            if !control.try_force_release_desktop_input() {
                handle.spawn(async move {
                    let _ = control.force_release_desktop_input().await;
                });
            }
            let snapshot = self.state.lock().unwrap();
            return Some(snapshot.desktop_input.clone());
        }
        None
    }

    #[cfg(test)]
    pub(crate) fn start_with_service_control_for_test(
        base: PathBuf,
        service_name: String,
        control: UserControlClient,
    ) -> Self {
        let (sender, mut receiver) = unbounded_channel();
        let state = Arc::new(Mutex::new(Snapshot::default()));
        let view = state.clone();
        #[cfg(windows)]
        let active_client = ActiveClient::default();
        #[cfg(windows)]
        let worker_client = active_client.clone();
        let options = WorkerOptions {
            standalone_only: false,
            service_name: service_name.clone(),
            service_pipe_name: ServiceConfig::new(Some(service_name.clone()), None)
                .expect("valid test service name")
                .user_pipe_name(),
        };
        std::thread::Builder::new()
            .name("miocube-node-test".into())
            .stack_size(8 * 1024 * 1024)
            .spawn(move || {
                tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .thread_stack_size(8 * 1024 * 1024)
                    .enable_all()
                    .build()
                    .expect("test node runtime")
                    .block_on(async move {
                        let (selection_tx, mut selection_rx) =
                            unbounded_channel::<SelectionDone>();
                        let mut node = Controller::new(
                            base,
                            options,
                            view,
                            #[cfg(windows)]
                            worker_client,
                            selection_tx,
                        );
                        node.attach_service_control(Arc::new(control));
                        node.refresh().await;
                        let mut clock = tokio::time::interval(Duration::from_millis(200));
                        clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                        loop {
                            tokio::select! {
                                response = node.service_poll.wait() => {
                                    node.finish_service_poll(response).await;
                                }
                                Some(done) = selection_rx.recv() => {
                                    node.finish_selection(done).await;
                                }
                                action = receiver.recv() => {
                                    let Some(action) = action else { break };
                                    let is_quit = matches!(action, Action::Quit(_));
                                    match node.perform(action).await {
                                        Ok(()) => {
                                            node.change(|state| {
                                                state.last_error = None;
                                            });
                                        }
                                        Err(error) => {
                                            node.change(|state| {
                                                let recorded = diagnostics::record_error(error.to_string());
                                                state.message = recorded
                                                    .as_ref()
                                                    .map(|entry| entry.text.clone())
                                                    .unwrap_or_default();
                                                state.last_error = recorded;
                                            });
                                        }
                                    }
                                    if is_quit {
                                        break;
                                    }
                                    node.refresh().await;
                                }
                                _ = clock.tick() => {
                                    node.advance().await;
                                    node.refresh().await;
                                }
                            }
                        }
                    });
            })
            .expect("test node worker");
        Worker {
            sender,
            state,
            #[cfg(windows)]
            active_client,
        }
    }
}

pub fn worker(base: PathBuf) -> &'static Worker {
    static WORKER: OnceLock<Worker> = OnceLock::new();
    WORKER.get_or_init(|| {
        let options = configured_worker_options();
        let (sender, mut receiver) = unbounded_channel();
        let state = Arc::new(Mutex::new(Snapshot::default()));
        let view = state.clone();
        #[cfg(windows)]
        let active_client = ActiveClient::default();
        #[cfg(windows)]
        let worker_client = active_client.clone();
        std::thread::Builder::new()
            .name("miocube-node".into())
            .stack_size(8 * 1024 * 1024)
            .spawn(move || {
                tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .thread_stack_size(8 * 1024 * 1024)
                    .enable_all()
                    .build()
                    .expect("node runtime")
                    .block_on(async {
                        #[cfg(windows)]
                        {
                            worker_client.lock().unwrap().runtime =
                                Some(tokio::runtime::Handle::current());
                        }
                        #[cfg(any(windows, test))]
                        let (selection_tx, mut selection_rx) =
                            unbounded_channel::<SelectionDone>();
                        let mut node = Controller::new(
                            base,
                            options,
                            view,
                            #[cfg(windows)]
                            worker_client,
                            #[cfg(any(windows, test))]
                            selection_tx,
                        );
                        if let Err(error) = node.open().await {
                            node.change(|state| {
                                state.stage = Stage::Unavailable;
                                let recorded = diagnostics::record_error(error.to_string());
                                state.message = recorded
                                    .as_ref()
                                    .map(|entry| entry.text.clone())
                                    .unwrap_or_default();
                                state.last_error = recorded;
                            });
                        }
                        let mut clock = tokio::time::interval(Duration::from_secs(2));
                        clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                        #[cfg(windows)]
                        let mut stream_clock = tokio::time::interval(Duration::from_millis(500));
                        #[cfg(windows)]
                        stream_clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                        loop {
                            #[cfg(any(windows, test))]
                            tokio::select! {
                                response = node.service_poll.wait() => {
                                    node.finish_service_poll(response).await;
                                }
                                _ = async {
                                    #[cfg(windows)]
                                    stream_clock.tick().await;
                                    #[cfg(not(windows))]
                                    pending::<()>().await;
                                } => {
                                    #[cfg(windows)]
                                    node.refresh_stream().await;
                                }
                                Some(done) = selection_rx.recv() => {
                                    node.finish_selection(done).await;
                                }
                                action = receiver.recv() => {
                                    let Some(action) = action else { break };
                                    match node.perform(action).await {
                                        Ok(()) => {
                                            node.change(|state| {
                                                state.last_error = None;
                                            });
                                        }
                                        Err(error) => {
                                            node.change(|state| {
                                                let recorded = diagnostics::record_error(error.to_string());
                                                state.message = recorded
                                                    .as_ref()
                                                    .map(|entry| entry.text.clone())
                                                    .unwrap_or_default();
                                                state.last_error = recorded;
                                            });
                                        }
                                    }
                                    if node.closed {
                                        break;
                                    }
                                    node.refresh().await;
                                    #[cfg(windows)]
                                    node.refresh_stream().await;
                                }
                                _ = clock.tick() => {
                                    node.advance().await;
                                    node.refresh().await;
                                }
                            }
                            #[cfg(not(any(windows, test)))]
                            tokio::select! {
                                response = node.service_poll.wait() => {
                                    node.finish_service_poll(response).await;
                                }
                                action = receiver.recv() => {
                                    let Some(action) = action else { break };
                                    match node.perform(action).await {
                                        Ok(()) => {
                                            node.change(|state| {
                                                state.last_error = None;
                                            });
                                        }
                                        Err(error) => {
                                            node.change(|state| {
                                                let recorded = diagnostics::record_error(error.to_string());
                                                state.message = recorded
                                                    .as_ref()
                                                    .map(|entry| entry.text.clone())
                                                    .unwrap_or_default();
                                                state.last_error = recorded;
                                            });
                                        }
                                    }
                                    node.refresh().await;
                                }
                                _ = clock.tick() => {
                                    node.advance().await;
                                    node.refresh().await;
                                }
                            }
                        }
                    });
            })
            .expect("node worker");
        Worker {
            sender, state,
            #[cfg(windows)]
            active_client,
        }
    })
}

#[cfg(any(windows, test))]
struct SelectionDone {
    id: u64,
    result: Result<OwnedFileSelection, ClientError>,
    #[cfg(windows)]
    external: Option<std::sync::mpsc::Sender<Result<(), String>>>,
}

#[cfg(any(windows, test))]
struct PendingSelection {
    id: u64,
    paths: Vec<PathBuf>,
    #[cfg(windows)]
    external: Option<std::sync::mpsc::Sender<Result<(), String>>>,
}

enum ClientBackend {
    Standalone,
    #[cfg_attr(not(any(windows, test)), allow(dead_code))]
    // Service attachment is Windows-only outside tests.
    ServiceAttached {
        service_name: String,
        #[cfg(windows)]
        pipe_name: String,
        control: Option<Arc<UserControlClient>>,
    },
}

type SnapshotResponse = Result<UserControlResponse, IpcError>;

#[derive(Default)]
struct ServiceSnapshotPoll {
    request: Option<Pin<Box<dyn Future<Output = SnapshotResponse> + Send>>>,
    stale: bool,
    #[cfg(any(windows, test))]
    links_seq: u64,
}

impl ServiceSnapshotPoll {
    async fn wait(&mut self) -> SnapshotResponse {
        match &mut self.request {
            Some(request) => request.await,
            None => pending().await,
        }
    }

    fn invalidate(&mut self) {
        // Keep the single RPC in flight, but don't apply an older view after a command.
        self.stale = self.request.is_some();
    }
}

struct Controller {
    #[cfg(any(windows, test))]
    base: PathBuf,
    path: PathBuf,
    options: WorkerOptions,
    backend: ClientBackend,
    service_poll: ServiceSnapshotPoll,
    state: Arc<Mutex<Snapshot>>,
    client: Option<Arc<NativeClient>>,
    #[cfg(windows)]
    active_client: ActiveClient,
    pairing: Option<NativePairing>,
    invitation: Option<ClientInvitation>,
    sync_job: Option<tokio::task::JoinHandle<()>>,
    #[cfg(any(windows, test))]
    shares: crate::shares::Controller,
    #[cfg(any(windows, test))]
    selection_tx: UnboundedSender<SelectionDone>,
    #[cfg(any(windows, test))]
    selection_seq: u64,
    #[cfg(any(windows, test))]
    selection_active: Option<Arc<std::sync::atomic::AtomicBool>>,
    #[cfg(any(windows, test))]
    selection_pending: Option<PendingSelection>,
    #[cfg(any(windows, test))]
    selection_task: Option<tokio::task::JoinHandle<()>>,
    #[cfg(any(windows, test))]
    closed: bool,
    #[cfg(windows)]
    desktop_input_error: bool,
    #[cfg(windows)]
    desktop_stream: Option<crate::desktop_stream::Controller>,
    #[cfg(any(windows, test))]
    links: crate::links::Controller,
    // Keep ownership while the worker lives, including when its window is hidden.
    lease: Option<HostLease>,
}

impl Controller {
    fn new(
        base: PathBuf,
        options: WorkerOptions,
        state: Arc<Mutex<Snapshot>>,
        #[cfg(windows)] active_client: ActiveClient,
        #[cfg(any(windows, test))] selection_tx: UnboundedSender<SelectionDone>,
    ) -> Self {
        Self {
            path: base.join("node"),
            #[cfg(any(windows, test))]
            base,
            options,
            backend: ClientBackend::Standalone,
            service_poll: ServiceSnapshotPoll::default(),
            state,
            client: None,
            #[cfg(windows)]
            active_client,
            pairing: None,
            invitation: None,
            sync_job: None,
            #[cfg(any(windows, test))]
            shares: Default::default(),
            #[cfg(any(windows, test))]
            selection_tx,
            #[cfg(any(windows, test))]
            selection_seq: 0,
            #[cfg(any(windows, test))]
            selection_active: None,
            #[cfg(any(windows, test))]
            selection_pending: None,
            #[cfg(any(windows, test))]
            selection_task: None,
            #[cfg(any(windows, test))]
            closed: false,
            #[cfg(windows)]
            desktop_input_error: false,
            #[cfg(windows)]
            desktop_stream: None,
            #[cfg(any(windows, test))]
            links: crate::links::Controller::new_service(),
            lease: None,
        }
    }

    fn change(&self, update: impl FnOnce(&mut Snapshot)) {
        update(&mut self.state.lock().expect("onboarding view state"));
    }

    fn set_client(&mut self, client: NativeClient) {
        let client = Arc::new(client);
        #[cfg(windows)]
        {
            self.active_client.lock().unwrap().client = Arc::downgrade(&client);
        }
        self.client = Some(client);
    }

    #[cfg(any(windows, test))]
    fn attach_service_control(&mut self, control: Arc<UserControlClient>) {
        let service_name = self.options.service_name.clone();
        #[cfg(windows)]
        let pipe_name = self.options.service_pipe_name.clone();
        #[cfg(windows)]
        {
            let mut active = self.active_client.lock().unwrap();
            active.client = std::sync::Weak::new();
            active.service_control = Some(Arc::clone(&control));
        }
        #[cfg(windows)]
        if self.desktop_stream.is_none() {
            let stream = crate::desktop_stream::Controller::new_service_companion(
                &self.base,
                pipe_name.clone(),
                service_name.clone(),
            );
            {
                let mut snapshot = self.state.lock().expect("onboarding view state");
                stream.seed_view(&mut snapshot.desktop_stream);
            }
            self.desktop_stream = Some(stream);
        }
        self.backend = ClientBackend::ServiceAttached {
            service_name: service_name.clone(),
            #[cfg(windows)]
            pipe_name,
            control: Some(control),
        };
        self.change(|state| {
            state.runtime_mode = RuntimeMode::ServiceAttached {
                service_name,
                pipe_connected: true,
                agent_active: false,
                agent_session_id: None,
            };
        });
    }

    fn service_control(&self) -> Option<Arc<UserControlClient>> {
        match &self.backend {
            ClientBackend::ServiceAttached { control, .. } => control.clone(),
            ClientBackend::Standalone => None,
        }
    }

    fn is_service_attached(&self) -> bool {
        matches!(self.backend, ClientBackend::ServiceAttached { .. })
    }

    fn mark_service_disconnected(&mut self, message: impl Into<String>) {
        let message = message.into();
        if let ClientBackend::ServiceAttached {
            service_name,
            control,
            ..
        } = &mut self.backend
        {
            let existing = control.take();
            let service_name = service_name.clone();
            self.service_poll = ServiceSnapshotPoll::default();
            #[cfg(windows)]
            {
                self.active_client.lock().unwrap().service_control = None;
            }
            let mut view = self.state.lock().expect("onboarding view state");
            let state = &mut *view;
            if let Some(existing) = existing {
                #[cfg(any(windows, test))]
                self.links.stop_service_probes(&mut state.links);
                #[cfg(windows)]
                state.desktop_stream.complete_open_request();
                existing.disconnect();
            }
            state.runtime_mode = RuntimeMode::ServiceAttached {
                service_name,
                pipe_connected: false,
                agent_active: false,
                agent_session_id: None,
            };
            if state.stage == Stage::Starting {
                state.stage = Stage::Unavailable;
            }
            let recorded = diagnostics::record_error(message);
            state.message = recorded
                .as_ref()
                .map(|entry| entry.text.clone())
                .unwrap_or_default();
            state.last_error = recorded;
            state.service_last_error = None;
        }
    }

    #[cfg(windows)]
    fn init_standalone_subsystems(&mut self) {
        self.links = crate::links::Controller::start(&self.base, &self.state);
        if self.desktop_stream.is_none() {
            let stream = crate::desktop_stream::Controller::new(&self.base);
            {
                let mut snapshot = self.state.lock().expect("onboarding view state");
                stream.seed_view(&mut snapshot.desktop_stream);
            }
            self.desktop_stream = Some(stream);
        }
    }

    #[cfg(not(windows))]
    fn init_standalone_subsystems(&mut self) {
        #[cfg(test)]
        {
            self.links = crate::links::Controller::start(&self.base, &self.state);
        }
    }

    async fn open(&mut self) -> Result<(), ClientError> {
        #[cfg(windows)]
        if !self.options.standalone_only {
            use miopunch_native_probe::windows_service::scm::{
                ServiceStatusKind, query_service_process_status,
            };
            let service_name = self.options.service_name.clone();
            let pipe_name = self.options.service_pipe_name.clone();
            let scm_status = query_service_process_status(&service_name);
            let stay_service_attached =
                !matches!(scm_status.kind(), ServiceStatusKind::NotInstalled);
            if stay_service_attached {
                // Service is installed (Running, Starting, Stopped, Stopping) or SCM
                // visibility is restricted: NEVER silently acquire HostLease or open
                // a second NativeClient! Fallback is allowed ONLY when SCM confirms
                // NotInstalled or the user explicitly passes `--standalone`.
                self.backend = ClientBackend::ServiceAttached {
                    service_name: service_name.clone(),
                    pipe_name: pipe_name.clone(),
                    control: None,
                };
                let stream = crate::desktop_stream::Controller::new_service_companion(
                    &self.base,
                    pipe_name.clone(),
                    service_name.clone(),
                );
                {
                    let mut snapshot = self.state.lock().expect("onboarding view state");
                    stream.seed_view(&mut snapshot.desktop_stream);
                    snapshot.runtime_mode = RuntimeMode::ServiceAttached {
                        service_name: service_name.clone(),
                        pipe_connected: false,
                        agent_active: false,
                        agent_session_id: None,
                    };
                }
                self.desktop_stream = Some(stream);
                match scm_status.kind() {
                    ServiceStatusKind::Unknown => {
                        self.mark_service_disconnected(format!(
                            "无法查询后台服务 {service_name} 状态，为避免双实例冲突已保持服务模式（可重试连接或以 --standalone 独立启动）"
                        ));
                        return Ok(());
                    }
                    ServiceStatusKind::Stopped | ServiceStatusKind::Stopping => {
                        self.mark_service_disconnected(format!(
                            "后台服务 {service_name} 已安装但当前未运行，为避免双实例冲突已保持服务模式（可在托盘启动服务，或以 --standalone 独立启动）"
                        ));
                        return Ok(());
                    }
                    _ => {}
                }
                match UserControlClient::connect_named_pipe_with_timeout(
                    &pipe_name,
                    &service_name,
                    Duration::from_secs(3),
                )
                .await
                {
                    Ok(control) => {
                        self.attach_service_control(Arc::new(control));
                        self.refresh().await;
                        return Ok(());
                    }
                    Err(error) => {
                        self.mark_service_disconnected(format!(
                            "后台服务 {service_name} 正在运行，但暂时无法连接控制管道：{error}"
                        ));
                        return Ok(());
                    }
                }
            }
        }

        self.backend = ClientBackend::Standalone;
        self.change(|state| state.runtime_mode = RuntimeMode::Standalone);
        self.init_standalone_subsystems();
        let lease = HostLease::acquire(&self.path)?;
        self.path = lease.directory().to_path_buf();
        if !self.path.exists() {
            self.lease = Some(lease);
            self.change(|state| state.stage = Stage::New);
            return Ok(());
        }
        let client = NativeClient::open(&self.path, Ipv4Addr::UNSPECIFIED).await?;
        self.lease = Some(lease);
        self.invitation = std::fs::read(self.path.join("client.invitation"))
            .ok()
            .and_then(|bytes| ClientInvitation::decode(&bytes).ok());
        self.set_client(client);
        self.refresh().await;
        Ok(())
    }

    async fn perform(&mut self, action: Action) -> Result<(), ClientError> {
        self.service_poll.invalidate();
        #[cfg(windows)]
        let stream_open = matches!(
            action,
            Action::DesktopStream(crate::desktop_stream::Action::Open(_))
        );
        let result = self.perform_action(action).await;
        #[cfg(windows)]
        if stream_open {
            self.change(|state| state.desktop_stream.complete_open_request());
        }
        result
    }

    async fn perform_action(&mut self, action: Action) -> Result<(), ClientError> {
        self.change(|state| state.message.clear());
        #[cfg(windows)]
        if let Action::ControlBackgroundService(start) = action {
            let service_name = self.options.service_name.clone();
            let result = tokio::task::spawn_blocking(move || {
                miopunch_native_probe::windows_service::scm::trigger_elevated_service_control(
                    &service_name,
                    start,
                )
            })
            .await
            .map_err(|error| ClientError::from(error.to_string()))?;
            result.map_err(ClientError::from)?;
            self.change(|state| {
                state.message = if start {
                    "已请求以管理员权限启动后台服务。".into()
                } else {
                    "已请求以管理员权限停止后台服务。".into()
                };
            });
            return Ok(());
        }
        if self.is_service_attached() {
            return self.perform_service(action).await;
        }
        match action {
            #[cfg(any(windows, test))]
            Action::Quit(done) => {
                let _ = done.send(self.close().await.map_err(|error| error.to_string()));
            }
            #[cfg(windows)]
            Action::ControlBackgroundService(_) => {}
            #[cfg(any(windows, test))]
            Action::Files(crate::shares::Action::Select(paths)) => {
                let _ = self.client()?;
                self.shares.clear_selection();
                self.start_selection(paths);
            }
            #[cfg(any(windows, test))]
            Action::Files(action) => {
                if matches!(action, crate::shares::Action::Clear(_)) {
                    self.cancel_pending_selection();
                }
                let client = self.client.clone().ok_or("节点尚未打开")?;
                self.shares.perform(&client, action).await?;
            }
            #[cfg(windows)]
            Action::ExternalShare(selection, done) => {
                let ready = self.state.lock().expect("onboarding view state").stage == Stage::Ready;
                if !ready {
                    let _ = done.send(Err("请先在 MioCube 完成入网，再分享文件。".into()));
                    return Err("请先在 MioCube 完成入网，再分享文件。".into());
                }
                self.start_external_selection(selection, done);
            }
            #[cfg(any(windows, test))]
            Action::DesktopInput(action) => action
                .run(self.client()?)
                .await
                .map_err(|error| crate::desktop_input::settings_error(&error))?,
            #[cfg(windows)]
            Action::DesktopStream(action) => {
                let client = self.client.clone().ok_or("节点尚未打开")?;
                if let Some(stream) = self.desktop_stream.as_mut() {
                    stream.perform(client, action).await;
                }
            }
            #[cfg(all(test, not(windows)))]
            Action::DesktopStream(_) => {}
            #[cfg(any(windows, test))]
            Action::StartPing(network, peer) => {
                let client = self.client.clone().ok_or("节点尚未打开")?;
                self.links
                    .start_ping(client, self.state.clone(), network, peer);
            }
            #[cfg(any(windows, test))]
            Action::StopPing(network, peer) => self.links.stop_ping(&self.state, network, peer),
            #[cfg(any(windows, test))]
            Action::StartThroughput(network, peer, mode) => {
                let client = self.client.clone().ok_or("节点尚未打开")?;
                self.links
                    .start_throughput(client, self.state.clone(), network, peer, mode);
            }
            #[cfg(any(windows, test))]
            Action::StopThroughput(network, peer) => {
                self.links.stop_throughput(&self.state, network, peer)
            }
            #[cfg(any(windows, test))]
            Action::MemberDataRelayEnabled(enabled) => {
                self.client()?
                    .set_member_data_relay_enabled(enabled)
                    .await?;
            }
            Action::Create(name) => {
                let alias = optional_alias(&name)?;
                self.require_new()?;
                self.change(|state| state.stage = Stage::Starting);
                let result =
                    NativeClient::create_named(&self.path, Ipv4Addr::UNSPECIFIED, alias.as_ref())
                        .await;
                self.install(result)?;
            }
            Action::ExportRecovery(path, receipt) => {
                let export = match self.client() {
                    Ok(client) => client.export_recovery_card_to(&path, None).await,
                    Err(error) => Err(error),
                };
                if let Some(receipt) = receipt {
                    if export.is_err() {
                        let _ = std::fs::remove_file(&path);
                    }
                    if receipt
                        .send(export.map_err(|error| error.to_string()))
                        .is_err()
                    {
                        let _ = std::fs::remove_file(&path);
                    }
                } else {
                    export?;
                    self.change(|state| state.message = "恢复卡已写入。请确认已妥善保存。".into());
                }
            }
            Action::RecoverySaved => self.client()?.acknowledge_recovery_saved().await?,
            Action::Join(text, name) => {
                let alias = optional_alias(&name)?;
                let invitation = ClientInvitation::decode(text.trim().as_bytes())
                    .map_err(|_| "邀请无效，请检查完整链接或二维码")?;
                if let Some(pairing) = self.pairing.take() {
                    pairing.close().await?;
                }
                self.require_new()?;
                self.change(|state| {
                    state.stage = Stage::Starting;
                    state.code.clear();
                });
                let result = NativeClient::join_named(
                    &self.path,
                    &invitation,
                    Ipv4Addr::UNSPECIFIED,
                    alias.as_ref(),
                )
                .await;
                self.install(result)?;
                self.invitation = Some(invitation);
                self.change(|state| state.stage = Stage::Contacting);
            }
            Action::Pair(name) => {
                let alias = optional_alias(&name)?;
                self.require_new()?;
                if self.pairing.is_some() {
                    return Ok(());
                }
                let pairing = NativePairing::start_named(
                    &self.path,
                    Ipv4Addr::UNSPECIFIED,
                    Default::default(),
                    alias,
                )
                .await?;
                let code = pairing.information().text()?;
                self.pairing = Some(pairing);
                self.change(|state| {
                    state.code = code;
                    state.stage = Stage::Pairing;
                });
            }
            Action::CancelPair => {
                if let Some(pairing) = self.pairing.take() {
                    pairing.close().await?;
                }
                self.change(|state| {
                    state.code.clear();
                    state.stage = Stage::New;
                });
            }
            Action::Invite => {
                let code = self.client()?.invitation().await?.text()?;
                self.change(|state| state.code = code);
            }
            Action::Deliver(text) => {
                let pairing = PairingInfo::decode(text.trim().as_bytes())
                    .map_err(|_| "配对信息无效，请扫描新设备显示的二维码")?;
                let client = self.client()?;
                client
                    .deliver_invitation(&pairing, &client.invitation().await?)
                    .await?;
                self.change(|state| state.message = "已把邀请发给该设备，等待加入申请。".into());
            }
            Action::Decide(applicant, id, approve) => {
                let client = self.client()?;
                let request = client
                    .requests()
                    .await?
                    .into_iter()
                    .find(|request| {
                        request.applicant.to_string() == applicant && request_id(request) == id
                    })
                    .ok_or("这条加入申请已处理")?;
                if approve {
                    client.approve(&request).await?;
                    self.change(|state| state.message = "已批准。等待对方保存入网资料。".into());
                } else {
                    client.reject(&request).await?;
                    self.change(|state| state.message = "已拒绝这次加入申请。".into());
                }
            }
            Action::Manage(id, action) => {
                let client = self.client()?;
                let target = id.parse()?;
                let proposal = client.propose_device_operation(action, target).await?;
                let operation = proposal["operation"]["id"]
                    .as_str()
                    .ok_or("缺少操作标识")?
                    .parse()?;
                if proposal["requires_genesis"] == false {
                    client.execute_device_operation(operation).await?;
                } else {
                    client.confirm_device_operation(operation).await?;
                }
                self.change(|state| state.message = "已保存这次设备权限变更。".into());
            }
            Action::SaveAlias(name) => {
                self.client()?.set_device_display_name(&name).await?;
                self.change(|state| state.message = "已保存设备别名。".into());
            }
            Action::UseSystemName => {
                self.client()?
                    .use_system_device_name()
                    .await
                    .map_err(|error| format!("无法使用机器名。{error}"))?;
                self.change(|state| state.message = "已切换为机器名。".into());
            }
            Action::ClipboardEnabled(true) => {
                self.client()?.enable_clipboard().await?;
            }
            Action::ClipboardEnabled(false) => {
                self.client()?.disable_clipboard().await?;
            }
            Action::ClipboardAccess(peer, allowed) => {
                crate::clipboard::set_access(self.client()?, &peer, allowed).await?;
            }
            Action::Retry => {
                let invitation = self.invitation.as_ref().ok_or("找不到原邀请")?;
                self.client()?.new_manual_attempt(invitation).await?;
            }
        }
        Ok(())
    }

    #[cfg(any(windows, test))]
    fn cancel_pending_selection(&mut self) {
        self.selection_seq = self.selection_seq.wrapping_add(1);
        if let Some(flag) = &self.selection_active {
            flag.store(true, std::sync::atomic::Ordering::Release);
        }
        if let Some(superseded) = self.selection_pending.take() {
            #[cfg(windows)]
            if let Some(tx) = superseded.external {
                let _ = tx.send(Err("系统分享已被新选择替换，请重新确认。".into()));
            }
            #[cfg(not(windows))]
            let _ = superseded;
        }
    }

    #[cfg(any(windows, test))]
    fn enqueue_selection(&mut self, mut pending: PendingSelection) {
        self.cancel_pending_selection();
        pending.id = self.selection_seq;
        if self.selection_active.is_some() {
            // Serialize blocking scans so repeated selections cannot accumulate
            // concurrent spawn_blocking threads or open file handles.
            self.selection_pending = Some(pending);
        } else {
            self.spawn_selection(pending);
        }
    }

    #[cfg(any(windows, test))]
    fn spawn_selection(&mut self, pending: PendingSelection) {
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.selection_active = Some(Arc::clone(&cancel));
        let tx = self.selection_tx.clone();
        self.selection_task = Some(tokio::spawn(async move {
            #[cfg(windows)]
            let (result, external) = match pending.external {
                Some(done) => (
                    crate::shares::Controller::open_external_selection_cancellable(
                        pending.paths,
                        cancel,
                    )
                    .await,
                    Some(done),
                ),
                None => (
                    OwnedFileSelection::open_cancellable(pending.paths, cancel)
                        .await
                        .map_err(ClientError::from),
                    None,
                ),
            };
            #[cfg(not(windows))]
            let result = OwnedFileSelection::open_cancellable(pending.paths, cancel)
                .await
                .map_err(ClientError::from);
            let _ = tx.send(SelectionDone {
                id: pending.id,
                result,
                #[cfg(windows)]
                external,
            });
        }));
    }

    #[cfg(any(windows, test))]
    fn start_selection(&mut self, paths: Vec<PathBuf>) {
        self.enqueue_selection(PendingSelection {
            id: 0,
            paths,
            #[cfg(windows)]
            external: None,
        });
    }

    #[cfg(windows)]
    fn start_external_selection(
        &mut self,
        selection: crate::windows_share::IncomingSelection,
        done: std::sync::mpsc::Sender<Result<(), String>>,
    ) {
        self.enqueue_selection(PendingSelection {
            id: 0,
            paths: selection.paths,
            external: Some(done),
        });
    }

    #[cfg(any(windows, test))]
    async fn finish_selection(&mut self, done: SelectionDone) {
        self.selection_active = None;
        self.selection_task = None;
        if !self.closed
            && let Some(next) = self.selection_pending.take()
        {
            self.spawn_selection(next);
        }
        if self.closed || done.id != self.selection_seq {
            #[cfg(windows)]
            if let Some(tx) = done.external {
                let _ = tx.send(Err("系统分享已结束，请重新选择文件。".into()));
            }
            return;
        }
        #[cfg(windows)]
        if let Some(external) = done.external {
            match self.shares.commit_external_selection(done.result, external) {
                Ok(()) => {
                    self.change(|state| {
                        state.external_share += 1;
                        state.last_error = None;
                    });
                }
                Err(error) => {
                    self.change(|state| {
                        let recorded = diagnostics::record_error(error.to_string());
                        state.message = recorded
                            .as_ref()
                            .map(|entry| entry.text.clone())
                            .unwrap_or_default();
                        state.last_error = recorded;
                    });
                }
            }
            self.refresh().await;
            return;
        }
        match done.result {
            Ok(files) => {
                self.shares.set_selection(files);
                self.change(|state| {
                    state.last_error = None;
                });
            }
            Err(error) => {
                self.change(|state| {
                    let recorded = diagnostics::record_error(error.to_string());
                    state.message = recorded
                        .as_ref()
                        .map(|entry| entry.text.clone())
                        .unwrap_or_default();
                    state.last_error = recorded;
                });
            }
        }
        self.refresh().await;
    }

    async fn perform_service(&mut self, action: Action) -> Result<(), ClientError> {
        #[cfg(any(windows, test))]
        if let Action::Quit(done) = action {
            let _ = done.send(self.close().await.map_err(|error| error.to_string()));
            return Ok(());
        }
        #[cfg(windows)]
        if let Action::ControlBackgroundService(_) = action {
            return Ok(());
        }
        if matches!(action, Action::Retry) && self.service_control().is_none() {
            self.try_reconnect_service().await;
            return Ok(());
        }
        let control = match self.service_control() {
            Some(control) => control,
            None => return Err("后台服务控制连接尚未就绪，正在重试…".into()),
        };
        let expect_ok = |resp: UserControlResponse| -> Result<(), ClientError> {
            match resp {
                UserControlResponse::Ok | UserControlResponse::Message { .. } => Ok(()),
                UserControlResponse::Error { message } => Err(message.into()),
                _ => Err("后台服务返回了意外的控制响应".into()),
            }
        };
        let call = |req: UserControlRequest| {
            let control = Arc::clone(&control);
            async move {
                control
                    .call(req)
                    .await
                    .map_err(|error| ClientError::from(error.to_string()))
            }
        };
        match action {
            #[cfg(any(windows, test))]
            Action::Quit(_) => unreachable!(),
            #[cfg(windows)]
            Action::ControlBackgroundService(_) => unreachable!(),
            #[cfg(any(windows, test))]
            Action::Files(crate::shares::Action::Select(paths)) => {
                self.shares.set_service_selection(paths);
            }
            #[cfg(any(windows, test))]
            Action::Files(action) => {
                if matches!(action, crate::shares::Action::Clear(_)) {
                    self.cancel_pending_selection();
                }
                self.shares.perform_service(control.as_ref(), action).await?;
            }
            #[cfg(windows)]
            Action::ExternalShare(_selection, done) => {
                let msg = miopunch_native_probe::windows_service::user_bridge::SERVICE_USER_FILE_IO_UNAVAILABLE.to_owned();
                let _ = done.send(Err(msg.clone()));
                return Err(msg.into());
            }
            #[cfg(any(windows, test))]
            Action::DesktopInput(action) => action
                .run_via_service(control.as_ref())
                .await
                .map_err(|error| crate::desktop_input::settings_error(&error))?,
            #[cfg(windows)]
            Action::DesktopStream(action) => {
                if let Some(stream) = self.desktop_stream.as_mut() {
                    stream.perform_service(control.as_ref(), action).await;
                }
            }
            #[cfg(all(test, not(windows)))]
            Action::DesktopStream(action) => match action {
                crate::desktop_stream::Action::HostEnabled(enabled) => {
                    expect_ok(
                        call(UserControlRequest::SetDesktopStreamHostEnabled { enabled }).await?,
                    )?;
                }
                crate::desktop_stream::Action::Access(peer, allowed) => {
                    expect_ok(
                        call(UserControlRequest::SetDesktopStreamAccess { peer, allowed }).await?,
                    )?;
                }
                crate::desktop_stream::Action::UpdatePrefs(
                    miopunch_native_probe::desktop_stream_experiment::ViewerPrefsPatch::HostMuteEnabled(
                        enabled,
                    ),
                ) => {
                    expect_ok(
                        call(UserControlRequest::SetDesktopStreamHostMuteEnabled { enabled })
                            .await?,
                    )?;
                }
                _ => {}
            },
            #[cfg(any(windows, test))]
            Action::StartPing(network, peer) => {
                self.links
                    .start_service_ping((*control).clone(), self.state.clone(), network, peer);
            }
            #[cfg(any(windows, test))]
            Action::StopPing(network, peer) => self.links.stop_ping(&self.state, network, peer),
            #[cfg(any(windows, test))]
            Action::StartThroughput(network, peer, mode) => {
                self.links.start_service_throughput(
                    (*control).clone(),
                    self.state.clone(),
                    network,
                    peer,
                    mode,
                );
            }
            #[cfg(any(windows, test))]
            Action::StopThroughput(network, peer) => {
                self.links
                    .stop_service_throughput(&control, &self.state, network, peer)
                    .await;
            }
            #[cfg(any(windows, test))]
            Action::MemberDataRelayEnabled(enabled) => {
                expect_ok(
                    call(UserControlRequest::SetMemberDataRelayEnabled { enabled }).await?,
                )?;
            }
            Action::Create(name) => {
                let alias = optional_alias_text(&name)?;
                self.change(|state| state.stage = Stage::Starting);
                expect_ok(call(UserControlRequest::CreateTeam { alias }).await?)?;
            }
            Action::ExportRecovery(path, receipt) => {
                // Request recovery card payload from Session 0 and write the file
                // locally in Medium-IL User Companion (never pass user paths to LocalSystem).
                let result: Result<(), ClientError> =
                    match call(UserControlRequest::ExportRecoveryCard).await {
                        Ok(UserControlResponse::RecoveryCard { card_text }) => {
                            let target = path.clone();
                            let write_res = tokio::task::spawn_blocking(move || {
                                miopunch_native_probe::windows_service::user_bridge::write_recovery_card_file(
                                    &target,
                                    &card_text,
                                )
                            })
                            .await
                            .map_err(|error| ClientError::from(error.to_string()))
                            .and_then(|res| res.map_err(|err| ClientError::from(err.to_string())));
                            match write_res {
                                Ok(()) => match call(UserControlRequest::MarkRecoveryExported).await {
                                    Ok(resp) => expect_ok(resp),
                                    Err(err) => Err(err),
                                },
                                Err(err) => Err(err),
                            }
                        }
                        Ok(UserControlResponse::Error { message }) => Err(message.into()),
                        Ok(_) => Err("后台服务返回了意外的恢复卡导出响应".into()),
                        Err(err) => Err(err),
                    };
                if let Some(receipt) = receipt {
                    if result.is_err() {
                        let _ = std::fs::remove_file(&path);
                    }
                    if receipt
                        .send(result.map_err(|error| error.to_string()))
                        .is_err()
                    {
                        let _ = std::fs::remove_file(&path);
                    }
                } else {
                    result?;
                    self.change(|state| state.message = "恢复卡已写入。请确认已妥善保存。".into());
                }
            }
            Action::RecoverySaved => {
                expect_ok(call(UserControlRequest::AcknowledgeRecoverySaved).await?)?;
            }
            Action::Join(text, name) => {
                let alias = optional_alias_text(&name)?;
                self.change(|state| {
                    state.stage = Stage::Starting;
                    state.code.clear();
                });
                expect_ok(
                    call(UserControlRequest::JoinTeam {
                        invitation_text: text.trim().to_owned(),
                        alias,
                    })
                    .await?,
                )?;
                self.change(|state| state.stage = Stage::Contacting);
            }
            Action::Pair(name) => {
                let alias = optional_alias_text(&name)?;
                match call(UserControlRequest::StartPairing { alias }).await? {
                    UserControlResponse::Code { code } => {
                        self.change(|state| {
                            state.code = code;
                            state.stage = Stage::Pairing;
                        });
                    }
                    UserControlResponse::Error { message } => return Err(message.into()),
                    _ => return Err("后台服务返回了意外的配对响应".into()),
                }
            }
            Action::CancelPair => {
                expect_ok(call(UserControlRequest::CancelPairing).await?)?;
                self.change(|state| {
                    state.code.clear();
                    state.stage = Stage::New;
                });
            }
            Action::Invite => match call(UserControlRequest::CreateInvitation).await? {
                UserControlResponse::Code { code } => {
                    self.change(|state| state.code = code);
                }
                UserControlResponse::Error { message } => return Err(message.into()),
                _ => return Err("后台服务返回了意外的邀请响应".into()),
            },
            Action::Deliver(text) => {
                expect_ok(
                    call(UserControlRequest::DeliverInvitation {
                        pairing_text: text.trim().to_owned(),
                    })
                    .await?,
                )?;
                self.change(|state| state.message = "已把邀请发给该设备，等待加入申请。".into());
            }
            Action::Decide(applicant, id, approve) => {
                expect_ok(
                    call(UserControlRequest::DecideAdmission {
                        applicant,
                        request_id: id,
                        approve,
                    })
                    .await?,
                )?;
                self.change(|state| {
                    state.message = if approve {
                        "已批准。等待对方保存入网资料。".into()
                    } else {
                        "已拒绝这次加入申请。".into()
                    };
                });
            }
            Action::Manage(id, action) => {
                expect_ok(
                    call(UserControlRequest::ManageDevice {
                        target: id,
                        action,
                    })
                    .await?,
                )?;
                self.change(|state| state.message = "已保存这次设备权限变更。".into());
            }
            Action::SaveAlias(name) => {
                expect_ok(call(UserControlRequest::SaveDeviceAlias { alias: name }).await?)?;
                self.change(|state| state.message = "已保存设备别名。".into());
            }
            Action::UseSystemName => {
                expect_ok(call(UserControlRequest::UseSystemDeviceName).await?)?;
                self.change(|state| state.message = "已切换为机器名。".into());
            }
            Action::ClipboardEnabled(enabled) => {
                expect_ok(call(UserControlRequest::SetClipboardEnabled { enabled }).await?)?;
            }
            Action::ClipboardAccess(peer, allowed) => {
                expect_ok(call(UserControlRequest::SetClipboardAccess { peer, allowed }).await?)?;
            }
            Action::Retry => {
                expect_ok(call(UserControlRequest::RetryAdmission).await?)?;
            }
        }
        Ok(())
    }

    async fn try_reconnect_service(&mut self) {
        #[cfg(windows)]
        {
            let (service_name, pipe_name) = match &self.backend {
                ClientBackend::ServiceAttached {
                    service_name,
                    pipe_name,
                    ..
                } => (service_name.clone(), pipe_name.clone()),
                ClientBackend::Standalone => return,
            };
            if let Ok(control) = UserControlClient::connect_named_pipe_with_timeout(
                &pipe_name,
                &service_name,
                Duration::from_millis(600),
            )
            .await
            {
                self.attach_service_control(Arc::new(control));
                self.change(|state| {
                    state.message.clear();
                    state.last_error = None;
                });
            }
        }
    }

    #[cfg(any(windows, test))]
    async fn close(&mut self) -> Result<(), ClientError> {
        self.service_poll = ServiceSnapshotPoll::default();
        self.cancel_pending_selection();
        #[cfg(windows)]
        if let Some(stream) = self.desktop_stream.as_mut() {
            stream.close().await;
        }
        self.links.stop_probes().await;
        if let ClientBackend::ServiceAttached { control, .. } = &mut self.backend {
            // Detach UI companion only — Session 0 background service keeps running!
            if let Some(existing) = control.take() {
                existing.disconnect();
            }
            #[cfg(windows)]
            {
                self.active_client.lock().unwrap().service_control = None;
            }
            self.shares.clear_selection();
            self.closed = true;
            return Ok(());
        }
        if let Some(sync) = self.sync_job.take() {
            sync.abort();
            let _ = sync.await;
        }
        if let Some(pairing) = self.pairing.take() {
            pairing.close().await?;
        }
        #[cfg(windows)]
        {
            self.active_client.lock().unwrap().client = std::sync::Weak::new();
        }
        if let Some(client) = self.client.take() {
            Arc::try_unwrap(client)
                .map_err(|_| "节点仍在使用中")?
                .close()
                .await?;
        }
        self.shares.clear_selection();
        self.links.finish_log();
        self.closed = true;
        Ok(())
    }

    fn require_new(&self) -> Result<(), ClientError> {
        if self.lease.is_none() {
            return Err("节点尚未打开".into());
        }
        if self.client.is_some() || self.path.exists() {
            return Err("这份实验数据已经有一个网络节点".into());
        }
        Ok(())
    }

    fn install(&mut self, result: Result<NativeClient, ClientError>) -> Result<(), ClientError> {
        match result {
            Ok(client) => {
                self.set_client(client);
                Ok(())
            }
            Err(error) => {
                self.change(|state| state.stage = Stage::New);
                Err(error)
            }
        }
    }

    fn client(&self) -> Result<&NativeClient, ClientError> {
        self.client.as_deref().ok_or_else(|| "节点尚未打开".into())
    }

    async fn advance(&mut self) {
        if self.is_service_attached() {
            if self.service_control().is_none() {
                self.try_reconnect_service().await;
            }
            return;
        }
        if let Some(pairing) = self.pairing.as_ref()
            && pairing.received().await
        {
            let pairing = self.pairing.take().expect("pairing checked");
            let result = async {
                let invitation = pairing.invitation().await?;
                let client = pairing.join(Ipv4Addr::UNSPECIFIED).await?;
                self.set_client(client);
                self.invitation = Some(invitation);
                Ok::<_, ClientError>(())
            }
            .await;
            self.change(|state| {
                state.code.clear();
                state.stage = if result.is_ok() {
                    Stage::Contacting
                } else {
                    Stage::New
                };
                match result {
                    Ok(()) => {
                        state.last_error = None;
                    }
                    Err(error) => {
                        let recorded = diagnostics::record_error(error.to_string());
                        state.message = recorded
                            .as_ref()
                            .map(|entry| entry.text.clone())
                            .unwrap_or_default();
                        state.last_error = recorded;
                    }
                }
            });
        }
        let Some(client) = &self.client else { return };
        let status = client.status().await;
        if status.membership_ended || status.manual_rejected {
            return;
        }
        #[cfg(windows)]
        if status.admission == AdmissionStage::Complete
            && status.recovery_saved
            && status.replacement_ready
        {
            if !client.desktop_input_status().capable || self.desktop_input_error {
                self.desktop_input_error = client.install_desktop_input().await.is_err();
            }
            if let Some(stream) = self.desktop_stream.as_mut() {
                stream.restore_host(client).await;
            }
        }
        if let Some(invitation) = &self.invitation {
            if status.admission == AdmissionStage::Complete {
                if self.sync_job.is_none() {
                    let client = client.clone();
                    let contact = invitation.address().clone();
                    self.sync_job = Some(tokio::spawn(async move {
                        let mut refresh = tokio::time::interval(Duration::from_secs(8));
                        refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                        loop {
                            refresh.tick().await;
                            if client.status().await.membership_ended {
                                break;
                            }
                            let _ = tokio::time::timeout(
                                Duration::from_secs(12),
                                client.sync_services(contact.clone()),
                            )
                            .await;
                        }
                    }));
                }
            } else {
                let result = client.request_admission(invitation).await;
                self.change(|state| {
                    state.message = if result.is_ok() {
                        String::new()
                    } else {
                        "正在重新联系邀请设备…".into()
                    };
                });
            }
        }
    }

    #[cfg(windows)]
    async fn refresh_stream(&mut self) {
        if self.is_service_attached() {
            self.start_service_poll().await;
            return;
        }
        let Some(client) = self.client.as_ref() else {
            return;
        };
        let (ready, previous) = {
            let state = self.state.lock().expect("onboarding view state");
            (state.stage == Stage::Ready, state.desktop_stream.clone())
        };
        let Some(stream_ctrl) = self.desktop_stream.as_mut() else {
            return;
        };
        if !ready {
            stream_ctrl.close().await;
            return;
        }
        let stream = stream_ctrl.snapshot(client, &previous).await;
        let mut input =
            crate::desktop_input::ViewState::read(client, true, self.desktop_input_error);
        self.change(|state| {
            input.sync_error_from(&state.desktop_input);
            state.desktop_input = input;
            state.desktop_stream = stream;
        });
    }

    async fn refresh(&mut self) {
        if self.is_service_attached() {
            self.start_service_poll().await;
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        let status = client.status().await;
        let stage = stage_from_status(
            status.recovery_saved,
            status.membership_ended,
            status.manual_rejected,
            status.admission,
            status.admission_attempt.map(|attempt| attempt.progress),
        );
        let devices: Vec<_> = status
            .node
            .members
            .iter()
            .map(|(key, role)| Device {
                id: key.to_string(),
                display_name: status.member_display_names.get(key).cloned(),
                own: *key == status.node.node_id,
                administrator: miopunch_native_probe::protocol_types::member_access(role.clone())
                    == MemberAccess::manage(),
            })
            .collect();
        let administrator = devices
            .iter()
            .any(|device| device.own && device.administrator);
        let requests = if administrator && stage == Stage::Ready {
            client
                .requests_with_display_names()
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|(request, display_name)| PendingRequest {
                    applicant: request.applicant.to_string(),
                    id: request_id(&request),
                    display_name,
                })
                .collect()
        } else {
            Vec::new()
        };
        let clipboard = if stage == Stage::Ready {
            crate::clipboard::Panel::read(&client, &devices).await.ok()
        } else {
            None
        };
        let holds_genesis = self.path.join("genesis.credential").is_file();
        #[cfg(any(windows, test))]
        let mut files = if stage == Stage::Ready {
            self.shares.snapshot(&client).await
        } else {
            Default::default()
        };
        #[cfg(any(windows, test))]
        let (links_seq, links) = if stage == Stage::Ready {
            let (seq, links) = self.links.read_member_links(&client).await;
            (seq, Some(links))
        } else {
            (self.links.next_seq().await, None)
        };
        let mut state = self.state.lock().expect("onboarding view state");
        state.administrator = administrator;
        state.holds_genesis = holds_genesis;
        state.devices = devices;
        state.requests = requests;
        state.display_name = status.display_name;
        state.has_device_alias = status.has_device_alias;
        state.stage = stage;
        state.clipboard = clipboard.map(|mut next| {
            next.sync_error_from(state.clipboard.as_ref());
            next
        });
        #[cfg(any(windows, test))]
        {
            files.sync_error_from(&state.files);
            state.files = files;
        }
        #[cfg(windows)]
        {
            let mut desktop_input = crate::desktop_input::ViewState::read(
                &client,
                state.stage == Stage::Ready,
                self.desktop_input_error,
            );
            desktop_input.sync_error_from(&state.desktop_input);
            state.desktop_input = desktop_input;
        }
        #[cfg(any(windows, test))]
        self.links.refresh(&mut state.links, links_seq, links);
    }

    async fn start_service_poll(&mut self) {
        if self.service_poll.request.is_some() {
            return;
        }
        let Some(control) = self.service_control() else {
            return;
        };
        #[cfg(any(windows, test))]
        {
            self.service_poll.links_seq = self.links.next_seq().await;
        }
        self.service_poll.stale = false;
        self.service_poll.request = Some(Box::pin(async move {
            control.call(UserControlRequest::GetUiSnapshot).await
        }));
    }

    async fn finish_service_poll(&mut self, response: SnapshotResponse) {
        self.service_poll.request = None;
        let stale = self.service_poll.stale;
        let snapshot = match response {
            Ok(_) | Err(IpcError::Timeout(_)) if stale => {
                self.start_service_poll().await;
                return;
            }
            Ok(UserControlResponse::UiSnapshot { snapshot }) => snapshot,
            Ok(UserControlResponse::Error { message }) => {
                self.change(|state| {
                    let recorded = diagnostics::record_error(message);
                    state.message = recorded
                        .as_ref()
                        .map(|entry| entry.text.clone())
                        .unwrap_or_default();
                    state.last_error = recorded;
                });
                return;
            }
            Ok(_) => return,
            Err(IpcError::Timeout(detail)) => {
                self.change(|state| {
                    state.last_error = diagnostics::record_error(format!(
                        "后台服务状态刷新超时（连接保持中）：{detail}"
                    ));
                });
                return;
            }
            Err(error) => {
                self.mark_service_disconnected(format!("后台服务控制连接已断开：{error}"));
                return;
            }
        };
        self.apply_service_snapshot(*snapshot).await;
    }

    async fn apply_service_snapshot(&mut self, snapshot: ServiceUiSnapshot) {
        let stage = stage_from_service_dto(snapshot.stage);
        let devices: Vec<Device> = snapshot
            .devices
            .iter()
            .map(|dev| Device {
                id: dev.id.clone(),
                display_name: dev.name.clone(),
                own: dev.current,
                administrator: dev.role == miocube_types::host_ipc::MemberRoleDto::Administrator,
            })
            .collect();
        let requests: Vec<PendingRequest> = snapshot
            .requests
            .iter()
            .map(|req| PendingRequest {
                applicant: req.applicant.clone(),
                id: req.id.clone(),
                display_name: req.name.clone(),
            })
            .collect();
        let clipboard = if stage == Stage::Ready {
            snapshot
                .clipboard
                .as_ref()
                .and_then(|dto| crate::clipboard::Panel::from_service_snapshot(dto, &devices).ok())
        } else {
            None
        };
        #[cfg(any(windows, test))]
        let mut files = if stage == Stage::Ready {
            snapshot
                .files
                .as_ref()
                .map(|dto| self.shares.snapshot_from_service(dto))
                .unwrap_or_default()
        } else {
            Default::default()
        };
        #[cfg(any(windows, test))]
        let links = if stage == Stage::Ready {
            snapshot.links.as_ref().and_then(|dto| {
                miopunch_native_probe::native_client::MemberLinks::try_from(dto.clone()).ok()
            })
        } else {
            None
        };
        #[cfg(windows)]
        let prev_stream = {
            self.state
                .lock()
                .expect("onboarding view state")
                .desktop_stream
                .clone()
        };
        #[cfg(windows)]
        let stream_view = if let Some(stream_ctrl) = self.desktop_stream.as_mut() {
            if stage == Stage::Ready {
                Some(
                    stream_ctrl
                        .snapshot_from_service(snapshot.desktop_stream.as_ref(), &prev_stream)
                        .await,
                )
            } else {
                stream_ctrl.request_close();
                None
            }
        } else {
            None
        };
        let service_name = if snapshot.runtime.service_name.is_empty() {
            self.options.service_name.clone()
        } else {
            snapshot.runtime.service_name.clone()
        };
        let mut state = self.state.lock().expect("onboarding view state");
        state.runtime_mode = RuntimeMode::ServiceAttached {
            service_name,
            pipe_connected: true,
            agent_active: snapshot.runtime.agent_connected,
            agent_session_id: snapshot.runtime.agent_session_id,
        };
        state.administrator = snapshot.administrator;
        state.holds_genesis = snapshot.holds_genesis;
        state.devices = devices;
        state.requests = requests;
        state.display_name = snapshot.display_name;
        state.has_device_alias = snapshot.has_device_alias;
        apply_service_pairing_code(&mut state, stage, snapshot.pairing_code);
        state.service_last_error =
            diagnostics::sync_error(state.service_last_error.as_ref(), snapshot.last_error);
        state.clipboard = clipboard.map(|mut next| {
            next.sync_error_from(state.clipboard.as_ref());
            next
        });
        #[cfg(any(windows, test))]
        {
            files.sync_error_from(&state.files);
            state.files = files;
        }
        #[cfg(any(windows, test))]
        if let Some(dto) = snapshot.desktop_input.as_ref() {
            let mut desktop_input =
                crate::desktop_input::ViewState::from_service_dto(dto, &state.desktop_input);
            desktop_input.sync_error_from(&state.desktop_input);
            state.desktop_input = desktop_input;
        }
        #[cfg(windows)]
        if let Some(stream) = stream_view {
            state.desktop_stream = stream;
        }
        #[cfg(all(test, not(windows)))]
        if let Some(dto) = snapshot.desktop_stream.as_ref() {
            state.desktop_stream.apply_service_dto(dto);
        }
        #[cfg(any(windows, test))]
        {
            crate::links::Controller::set_service_log_status(
                &mut state.links,
                snapshot.runtime.active_log_path,
                snapshot.runtime.log_error,
            );
            self.links
                .refresh(&mut state.links, self.service_poll.links_seq, links);
        }
    }
}

fn apply_service_pairing_code(state: &mut Snapshot, stage: Stage, code: Option<String>) {
    if stage == Stage::Pairing {
        state.code = code.unwrap_or_default();
    } else if state.stage == Stage::Pairing {
        state.code.clear();
    }
    state.stage = stage;
}

pub(crate) fn stage_from_service_dto(stage: ServiceNodeStage) -> Stage {
    match stage {
        ServiceNodeStage::New => Stage::New,
        ServiceNodeStage::Starting => Stage::Starting,
        ServiceNodeStage::Pairing => Stage::Pairing,
        ServiceNodeStage::Contacting => Stage::Contacting,
        ServiceNodeStage::WaitingApproval => Stage::AwaitingApproval,
        ServiceNodeStage::Joining => Stage::Saving,
        ServiceNodeStage::Rejected => Stage::Rejected,
        ServiceNodeStage::Left => Stage::Removed,
        ServiceNodeStage::RecoveryRequired => Stage::Recovery,
        ServiceNodeStage::Ready => Stage::Ready,
    }
}

pub(crate) fn stage_from_status(
    recovery_saved: bool,
    membership_ended: bool,
    manual_rejected: bool,
    admission: AdmissionStage,
    admission_progress: Option<ApplicationProgress>,
) -> Stage {
    if !recovery_saved {
        Stage::Recovery
    } else if membership_ended {
        Stage::Removed
    } else if manual_rejected {
        Stage::Rejected
    } else if admission == AdmissionStage::Complete {
        Stage::Ready
    } else if matches!(
        admission,
        AdmissionStage::Approved | AdmissionStage::PendingMaterials
    ) {
        Stage::Saving
    } else if admission == AdmissionStage::AwaitingApproval
        && admission_progress == Some(ApplicationProgress::Delivered)
    {
        Stage::AwaitingApproval
    } else {
        Stage::Contacting
    }
}

fn optional_alias(name: &str) -> Result<Option<DeviceAlias>, ClientError> {
    if name.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(DeviceAlias::new(name)?))
}

fn optional_alias_text(name: &str) -> Result<Option<String>, ClientError> {
    if optional_alias(name)?.is_none() {
        return Ok(None);
    }
    Ok(Some(name.trim().to_owned()))
}

fn request_id(request: &AdmissionRequest) -> String {
    request
        .request_id
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pending_service_snapshot_does_not_delay_worker_quit() {
        let (selection_tx, _selection_rx) = unbounded_channel();
        let mut node = Controller::new(
            PathBuf::new(),
            configured_worker_options(),
            Arc::new(Mutex::new(Snapshot::default())),
            #[cfg(windows)]
            ActiveClient::default(),
            selection_tx,
        );
        let (reply, response) = tokio::sync::oneshot::channel::<SnapshotResponse>();
        node.service_poll.request = Some(Box::pin(async move { response.await.unwrap() }));
        let (done, closed) = tokio::sync::oneshot::channel();
        tokio::select! {
            biased;
            _ = node.service_poll.wait() => panic!("snapshot should still be pending"),
            action = std::future::ready(Action::Quit(done)) => node.perform(action).await.unwrap(),
        }
        assert!(closed.await.unwrap().is_ok());
        assert!(node.service_poll.request.is_none());
        assert!(reply.is_closed());
    }

    #[test]
    fn service_pairing_code_clears_on_missing_code_or_transition_to_ready() {
        let mut view = Snapshot::default();
        apply_service_pairing_code(&mut view, Stage::Pairing, Some("pair".into()));
        assert_eq!(view.code, "pair");
        apply_service_pairing_code(&mut view, Stage::Pairing, None);
        assert!(view.code.is_empty());

        apply_service_pairing_code(&mut view, Stage::Pairing, Some("pair".into()));
        apply_service_pairing_code(&mut view, Stage::Ready, None);
        assert!(view.code.is_empty());

        view.code = "invite".into();
        apply_service_pairing_code(&mut view, Stage::Ready, None);
        assert_eq!(view.code, "invite");
    }
}

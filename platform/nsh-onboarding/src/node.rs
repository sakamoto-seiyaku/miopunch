//! Drives the same NativeClient and NativePairing operations as the existing hosts.
use miopunch_native_probe::{
    client_host::HostLease,
    device_operation::DeviceAction,
    invitation_pairing::PairingInfo,
    manual_admission::{AdmissionRequest, AdmissionStage},
    native_client::{ClientError, ClientInvitation, DeviceAlias, NativeClient},
    native_pairing::NativePairing,
};
#[cfg(any(windows, test))]
use miopunch_native_probe::{
    management_auth::NetworkAnchor,
    native_client::{EndpointId, LinkThroughputMode},
};
use p2panda_auth::Access;
use std::{
    net::Ipv4Addr,
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
use tokio::sync::{
    mpsc::{UnboundedSender, unbounded_channel},
    oneshot,
};

use crate::diagnostics::{self, DiagnosticError};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Device {
    pub id: String,
    pub display_name: Option<String>,
    pub own: bool,
    pub administrator: bool,
}

#[derive(Clone, PartialEq)]
pub struct PendingRequest {
    pub applicant: String,
    pub id: String,
    pub display_name: Option<String>,
}

#[derive(Clone, Default, PartialEq)]
pub struct Snapshot {
    pub stage: Stage,
    pub devices: Vec<Device>,
    pub requests: Vec<PendingRequest>,
    pub display_name: Option<String>,
    pub has_device_alias: bool,
    pub administrator: bool,
    pub holds_genesis: bool,
    pub code: String,
    pub message: String,
    pub(crate) last_error: Option<DiagnosticError>,
    #[cfg(any(windows, test))]
    pub files: crate::shares::Snapshot,
    #[cfg(windows)]
    pub external_share: u64,
    #[cfg(any(windows, test))]
    pub desktop_input: crate::desktop_input::ViewState,
    #[cfg(any(windows, test))]
    pub(crate) desktop_stream: crate::desktop_stream::ViewState,
    #[cfg(any(windows, test))]
    pub links: crate::links::Snapshot,
    pub clipboard: Option<crate::clipboard::Panel>,
}

#[derive(Clone, Default, PartialEq)]
pub enum Stage {
    #[default]
    Starting,
    Unavailable,
    New,
    Recovery,
    Pairing,
    Joining,
    Saving,
    Rejected,
    Ready,
    Removed,
}

pub enum Action {
    Create(String),
    ExportRecovery(PathBuf, Option<oneshot::Sender<Result<(), String>>>),
    RecoverySaved,
    Join(String, String),
    Pair(String),
    CancelPair,
    Invite,
    Deliver(String),
    Decide(String, String, bool),
    Manage(String, DeviceAction),
    SaveAlias(String),
    UseSystemName,
    Retry,
    ClipboardEnabled(bool),
    ClipboardAccess(String, bool),
    #[cfg(any(windows, test))]
    Files(crate::shares::Action),
    #[cfg(windows)]
    ExternalShare(
        crate::windows_share::IncomingSelection,
        std::sync::mpsc::Sender<Result<(), String>>,
    ),
    #[cfg(any(windows, test))]
    DesktopInput(crate::desktop_input::Action),
    #[cfg(any(windows, test))]
    DesktopStream(crate::desktop_stream::Action),
    #[cfg(any(windows, test))]
    StartPing(NetworkAnchor, EndpointId),
    #[cfg(any(windows, test))]
    StopPing(NetworkAnchor, EndpointId),
    #[cfg(any(windows, test))]
    StartThroughput(NetworkAnchor, EndpointId, LinkThroughputMode),
    #[cfg(any(windows, test))]
    StopThroughput(NetworkAnchor, EndpointId),
    #[cfg(any(windows, test))]
    MemberDataRelayEnabled(bool),
    #[cfg(windows)]
    Quit(oneshot::Sender<Result<(), String>>),
}

#[cfg(windows)]
type ActiveClient = Arc<Mutex<std::sync::Weak<NativeClient>>>;

pub struct Worker {
    pub sender: UnboundedSender<Action>,
    pub state: Arc<Mutex<Snapshot>>,
    #[cfg(windows)]
    pub(crate) active_client: ActiveClient,
}

impl Worker {
    #[cfg(windows)]
    pub(crate) fn force_release_desktop_input(&self) -> Option<crate::desktop_input::ViewState> {
        // Reclaim must not wait behind a layout save or another network action.
        let active = self.active_client.lock().unwrap();
        let client = active.upgrade()?;
        client.force_release_desktop_input();
        let mut snapshot = self.state.lock().unwrap();
        snapshot.desktop_input.refresh_status(&client);
        Some(snapshot.desktop_input.clone())
    }
}

pub fn worker(base: PathBuf) -> &'static Worker {
    static WORKER: OnceLock<Worker> = OnceLock::new();
    WORKER.get_or_init(|| {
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
                        let mut node = Controller::new(
                            base, view,
                            #[cfg(windows)]
                            worker_client,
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
                        let mut stream_clock = tokio::time::interval(Duration::from_millis(500));
                        stream_clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                        loop {
                            tokio::select! {
                                _ = stream_clock.tick(), if cfg!(windows) => {
                                    #[cfg(windows)]
                                    node.refresh_stream().await;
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
                                    #[cfg(windows)]
                                    node.refresh_stream().await;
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

struct Controller {
    path: PathBuf,
    state: Arc<Mutex<Snapshot>>,
    client: Option<Arc<NativeClient>>,
    #[cfg(windows)]
    active_client: ActiveClient,
    pairing: Option<NativePairing>,
    invitation: Option<ClientInvitation>,
    sync_job: Option<tokio::task::JoinHandle<()>>,
    #[cfg(any(windows, test))]
    shares: crate::shares::Controller,
    #[cfg(windows)]
    desktop_input_error: bool,
    #[cfg(windows)]
    desktop_stream: crate::desktop_stream::Controller,
    #[cfg(any(windows, test))]
    links: crate::links::Controller,
    // Keep ownership while the worker lives, including when its window is hidden.
    lease: Option<HostLease>,
}

impl Controller {
    fn new(
        base: PathBuf,
        state: Arc<Mutex<Snapshot>>,
        #[cfg(windows)] active_client: ActiveClient,
    ) -> Self {
        #[cfg(any(windows, test))]
        let links = crate::links::Controller::start(&base, &state);
        #[cfg(windows)]
        let desktop_stream = crate::desktop_stream::Controller::new(&base);
        #[cfg(windows)]
        {
            let mut snapshot = state.lock().expect("onboarding view state");
            desktop_stream.seed_view(&mut snapshot.desktop_stream);
        }
        Self {
            path: base.join("node"),
            state,
            client: None,
            #[cfg(windows)]
            active_client,
            pairing: None,
            invitation: None,
            sync_job: None,
            #[cfg(any(windows, test))]
            shares: Default::default(),
            #[cfg(windows)]
            desktop_input_error: false,
            #[cfg(windows)]
            desktop_stream,
            #[cfg(any(windows, test))]
            links,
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
            *self.active_client.lock().unwrap() = Arc::downgrade(&client);
        }
        self.client = Some(client);
    }

    async fn open(&mut self) -> Result<(), ClientError> {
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
        self.change(|state| state.message.clear());
        match action {
            #[cfg(windows)]
            Action::Quit(done) => {
                let _ = done.send(self.close().await.map_err(|error| error.to_string()));
            }
            #[cfg(any(windows, test))]
            Action::Files(action) => {
                let client = self.client.clone().ok_or("节点尚未打开")?;
                self.shares.perform(&client, action).await?;
            }
            #[cfg(windows)]
            Action::ExternalShare(selection, done) => {
                let ready = self.state.lock().expect("onboarding view state").stage == Stage::Ready;
                let result = if ready {
                    self.shares.select_external(selection).await
                } else {
                    Err("请先在 MioCube 完成入网，再分享文件。".into())
                };
                if done
                    .send(result.as_ref().map(|_| ()).map_err(ToString::to_string))
                    .is_err()
                {
                    if result.is_ok() {
                        self.shares.clear_selection();
                    }
                    return Err("系统分享已结束，请重新选择文件。".into());
                }
                if result.is_ok() {
                    self.change(|state| state.external_share += 1);
                }
                result?;
            }
            #[cfg(any(windows, test))]
            Action::DesktopInput(action) => action
                .run(self.client()?)
                .await
                .map_err(|error| crate::desktop_input::settings_error(&error))?,
            #[cfg(windows)]
            Action::DesktopStream(action) => {
                let client = self.client.clone().ok_or("节点尚未打开")?;
                self.desktop_stream.perform(client, action).await;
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
                let export = self.client()?.export_recovery_card_to(&path, None).await;
                if let Some(receipt) = receipt {
                    let _ = receipt.send(export.map_err(|error| error.to_string()));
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
                self.change(|state| state.stage = Stage::Joining);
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

    #[cfg(windows)]
    async fn close(&mut self) -> Result<(), ClientError> {
        self.desktop_stream.close().await;
        self.links.stop_probes().await;
        if let Some(sync) = self.sync_job.take() {
            sync.abort();
            let _ = sync.await;
        }
        if let Some(pairing) = self.pairing.take() {
            pairing.close().await?;
        }
        #[cfg(windows)]
        {
            *self.active_client.lock().unwrap() = std::sync::Weak::new();
        }
        if let Some(client) = self.client.take() {
            Arc::try_unwrap(client)
                .map_err(|_| "节点仍在使用中")?
                .close()
                .await?;
        }
        self.shares.clear_selection();
        self.links.finish_log();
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
                    Stage::Joining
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
            self.desktop_stream.restore_host(client).await;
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
        let Some(client) = self.client.as_ref() else {
            return;
        };
        let (ready, previous) = {
            let state = self.state.lock().expect("onboarding view state");
            (state.stage == Stage::Ready, state.desktop_stream.clone())
        };
        if !ready {
            self.desktop_stream.close().await;
            return;
        }
        let stream = self.desktop_stream.snapshot(client, &previous).await;
        let mut input =
            crate::desktop_input::ViewState::read(client, true, self.desktop_input_error);
        self.change(|state| {
            input.sync_error_from(&state.desktop_input);
            state.desktop_input = input;
            state.desktop_stream = stream;
        });
    }

    async fn refresh(&mut self) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let status = client.status().await;
        let stage = if !status.recovery_saved {
            Stage::Recovery
        } else if status.membership_ended {
            Stage::Removed
        } else if status.manual_rejected {
            Stage::Rejected
        } else if status.admission == AdmissionStage::Complete {
            Stage::Ready
        } else if status.admission == AdmissionStage::PendingMaterials {
            Stage::Saving
        } else {
            Stage::Joining
        };
        let devices: Vec<_> = status
            .node
            .members
            .iter()
            .map(|(key, role)| Device {
                id: key.to_string(),
                display_name: status.member_display_names.get(key).cloned(),
                own: *key == status.node.node_id,
                administrator: *role == Access::manage(),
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
        let links = if stage == Stage::Ready {
            Some(client.member_links().await)
        } else {
            None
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
        self.links.refresh(&mut state.links, links);
    }
}

fn optional_alias(name: &str) -> Result<Option<DeviceAlias>, ClientError> {
    if name.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(DeviceAlias::new(name)?))
}

fn request_id(request: &AdmissionRequest) -> String {
    request
        .request_id
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

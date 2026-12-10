//! Adapt authenticated LocalAPI calls to the NSH controller's command loop.

use super::{Controller, Stage, manage_standalone_device};
use crate::node::{Action, Snapshot};
use miocube_types::{
    device::DeviceAction,
    host_ipc::{
        FileTaskStatusDto, LocalApiErrorCode as Code, LocalApiRequest as Request,
        LocalApiResponse as Response, LocalApiStage as ApiStage,
    },
};
use miopunch_native_probe::{
    local_api::{
        LocalApiFileOperation, LocalApiHostFuture, LocalApiHostHooks, LocalApiHostNode,
        LocalApiLiveClient,
    },
    native_client::{ClientError, ClientInvitation, DeviceAlias, NativeClient},
    service_policy::{GuestInvitation, Service},
    windows_service::user_bridge::UserBridgeCancellationToken as CancellationToken,
};
use std::{
    net::Ipv4Addr,
    sync::{Arc, Mutex, Weak},
};
use tokio::sync::{mpsc, oneshot};

pub(in super::super) struct StandaloneHost {
    calls: mpsc::Sender<StandaloneCall>,
    view: Arc<Mutex<Snapshot>>,
    // Only the controller owns the published client. Requests can borrow a
    // generation, with a token that is revoked before its runtime retires.
    live: Mutex<Option<(Weak<NativeClient>, CancellationToken)>>,
}

pub(in super::super) struct StandaloneCall {
    operation: Operation,
    reply: oneshot::Sender<Response>,
}

enum Operation {
    Request(Request),
    SetService(Service, bool),
    CleanupPartial(String),
}

impl StandaloneHost {
    pub(super) fn publish(&self, client: &Arc<NativeClient>) {
        let previous = self
            .live
            .lock()
            .unwrap()
            .replace((Arc::downgrade(client), CancellationToken::new()));
        debug_assert!(previous.is_none(), "retire before replacing the client");
    }

    pub(super) fn unpublish(&self) {
        if let Some((_, cancel)) = self.live.lock().unwrap().take() {
            cancel.cancel();
        }
    }

    async fn call(&self, operation: Operation) -> Response {
        let (reply, result) = oneshot::channel();
        if self
            .calls
            .send(StandaloneCall { operation, reply })
            .await
            .is_err()
        {
            return error(Code::Cancelled, "the NSH host stopped");
        }
        // Once enqueued, the controller finishes the operation even if the
        // requesting pipe disconnects before receiving the reply.
        result
            .await
            .unwrap_or_else(|_| error(Code::Cancelled, "the NSH host stopped"))
    }
}

impl LocalApiHostHooks for StandaloneHost {
    fn node(&self) -> LocalApiHostNode {
        let live = self.live.lock().unwrap();
        if let Some((client, cancel)) = live.as_ref()
            && let Some(client) = client.upgrade()
        {
            return LocalApiHostNode::Running(LocalApiLiveClient {
                client,
                cancel: cancel.clone(),
            });
        }
        LocalApiHostNode::Inactive(match self.view.lock().unwrap().stage {
            Stage::Down => ApiStage::Down,
            Stage::Starting => ApiStage::Starting,
            Stage::Pairing => ApiStage::Pairing,
            _ => ApiStage::Unconfigured,
        })
    }

    fn lifecycle(self: Arc<Self>, request: &Request) -> LocalApiHostFuture<'_> {
        let request = request.clone();
        Box::pin(async move { self.call(Operation::Request(request)).await })
    }

    fn set_service(&self, service: Service, enabled: bool) -> LocalApiHostFuture<'_> {
        Box::pin(self.call(Operation::SetService(service, enabled)))
    }

    fn files<'a>(&'a self, operation: LocalApiFileOperation<'a>) -> LocalApiHostFuture<'a> {
        let request = match operation {
            LocalApiFileOperation::List => Request::FilesList,
            LocalApiFileOperation::Approve(task) => Request::FileApprove {
                task_id: task.to_owned(),
            },
            LocalApiFileOperation::Reject(task) => Request::FileReject {
                task_id: task.to_owned(),
            },
            LocalApiFileOperation::Cancel(task) => Request::FileCancel {
                task_id: task.to_owned(),
            },
            LocalApiFileOperation::Resume(task) => Request::FileResume {
                task_id: task.to_owned(),
            },
            LocalApiFileOperation::CleanupPartial(task) => {
                return Box::pin(self.call(Operation::CleanupPartial(task.to_owned())));
            }
        };
        Box::pin(self.call(Operation::Request(request)))
    }
}

type ApiResult = Result<Response, Response>;

impl Controller {
    pub(in super::super) fn bind_standalone_api(
        &mut self,
    ) -> (Arc<StandaloneHost>, mpsc::Receiver<StandaloneCall>) {
        let (calls, incoming) = mpsc::channel(32);
        let host = Arc::new(StandaloneHost {
            calls,
            view: self.state.clone(),
            live: Mutex::default(),
        });
        if let Some(client) = &self.client {
            host.publish(client);
        }
        self.standalone_host = Some(host.clone());
        (host, incoming)
    }

    pub(in super::super) async fn serve_standalone_call(&mut self, call: StandaloneCall) {
        // Keep the larger child futures out of the controller's inline async state.
        let result = match call.operation {
            Operation::Request(request) => Box::pin(self.standalone_request(&request)).await,
            Operation::SetService(service, enabled) => {
                self.standalone_set_service(service, enabled).await
            }
            Operation::CleanupPartial(task) => match self.local_api_client() {
                Ok(client) => client
                    .clear_file_partial(&task)
                    .await
                    .map(|()| Response::Ok)
                    .map_err(failed("could not clean up the partial transfer")),
                Err(error) => Err(error),
            },
        };
        Box::pin(self.refresh()).await;
        #[cfg(windows)]
        Box::pin(self.refresh_stream()).await;
        let _ = call.reply.send(result.unwrap_or_else(|error| error));
    }

    pub(super) async fn advance_standalone_guest(&mut self) {
        if self.invitation.is_some() || self.sync_job.as_ref().is_some_and(|job| !job.is_finished())
        {
            return;
        }
        let Some(client) = self.client.as_ref() else {
            return;
        };
        if self.standalone_guest_stage(client).await != Some(Stage::Contacting) {
            return;
        }
        let client = client.clone();
        self.sync_job = Some(tokio::spawn(async move {
            let _ = Box::pin(client.redeem_guest()).await;
        }));
    }

    pub(super) async fn standalone_guest_stage(&self, client: &NativeClient) -> Option<Stage> {
        self.standalone_host.as_ref()?;
        let guest = client.guest_status().await.ok()??;
        match guest["stage"].as_str()? {
            "GuestPending" => Some(Stage::Contacting),
            "GuestActive" => Some(Stage::Ready),
            "GuestEnded" | "GuestExpired" => Some(Stage::GuestEnded),
            _ => None,
        }
    }

    async fn standalone_request(&mut self, request: &Request) -> ApiResult {
        match request {
            Request::Up => self.standalone_up().await,
            Request::Down => self.standalone_down().await,
            Request::Init { alias } => {
                self.require_idle()?;
                Box::pin(self.create_standalone(parse_alias(alias.as_deref())?.as_ref()))
                    .await
                    .map_err(failed("could not initialize the node"))?;
                Ok(Response::Ok)
            }
            Request::Join {
                credential,
                alias,
                precode,
            } => {
                self.require_idle()?;
                let alias = parse_alias(alias.as_deref())?;
                self.standalone_join(credential.as_str().trim(), alias, *precode)
                    .await
            }
            Request::PairStart { alias } => {
                let alias = parse_alias(alias.as_deref())?;
                if self.pairing.is_none() {
                    self.require_idle()?;
                }
                let code = Box::pin(self.pair_standalone(alias))
                    .await
                    .map_err(failed("could not start pairing"))?;
                Ok(Response::PairingStarted {
                    pairing_text: code.into(),
                })
            }
            Request::PairCancel => {
                self.cancel_standalone_pair()
                    .await
                    .map_err(failed("could not stop pairing"))?;
                Ok(Response::Ok)
            }
            Request::LeaveNetwork { confirm } => {
                let client = self.local_api_client()?;
                if !confirm {
                    return Err(error(
                        Code::ConfirmationRequired,
                        "confirm leaving the network",
                    ));
                }
                let id = client.address().id.to_string();
                Box::pin(manage_standalone_device(client, DeviceAction::Leave, &id))
                    .await
                    .map_err(failed("could not leave the network"))?;
                Ok(Response::Ok)
            }
            Request::AcknowledgeRecoverySaved => {
                self.local_api_client()?;
                // LocalAPI records the export before dispatching this lifecycle request.
                Box::pin(self.perform(Action::RecoverySaved))
                    .await
                    .map_err(failed("could not acknowledge the saved recovery card"))?;
                Ok(Response::Ok)
            }
            Request::FilesList => Ok(Response::Files {
                tasks: self
                    .local_api_client()?
                    .file_tasks()
                    .iter()
                    .map(|task| {
                        let mut dto = FileTaskStatusDto::from(task);
                        dto.local_path = None;
                        dto
                    })
                    .collect(),
            }),
            Request::FileApprove { task_id } => {
                file_decision(self.local_api_client()?.approve_file(task_id))
            }
            Request::FileReject { task_id } => {
                file_decision(self.local_api_client()?.reject_file(task_id))
            }
            Request::FileCancel { task_id } => {
                file_decision(self.local_api_client()?.cancel_file(task_id))
            }
            Request::FileResume { task_id } => {
                self.local_api_client()?
                    .continue_file(task_id)
                    .await
                    .map_err(failed("could not resume the file transfer"))?;
                Ok(Response::Ok)
            }
            _ => Err(error(
                Code::Unsupported,
                "operation is not owned by the NSH host",
            )),
        }
    }

    async fn standalone_set_service(&mut self, service: Service, enabled: bool) -> ApiResult {
        self.local_api_client()?;
        let action = match service {
            Service::Clipboard => Action::ClipboardEnabled(enabled),
            Service::Files => Action::Files(crate::shares::Action::Receive(enabled)),
            _ => {
                return Err(error(
                    Code::Unsupported,
                    "service is not owned by the NSH host",
                ));
            }
        };
        Box::pin(self.perform(action))
            .await
            .map_err(failed("could not change the service"))?;
        Ok(Response::Ok)
    }

    async fn standalone_up(&mut self) -> ApiResult {
        if self.client.is_some() {
            return Ok(Response::Ok);
        }
        if self.pairing.is_some() {
            return Err(error(Code::Conflict, "finish or cancel pairing first"));
        }
        if self.lease.is_none() || !self.path.exists() {
            return Err(error(Code::Unconfigured, "initialize or join a node first"));
        }
        let previous = self.state.lock().unwrap().stage.clone();
        self.change(|state| state.stage = Stage::Starting);
        if Box::pin(self.open_saved_standalone()).await.is_err() {
            self.change(|state| state.stage = previous);
            return Err(error(Code::Internal, "could not reopen the saved node"));
        }
        self.change(|state| {
            state.last_error = None;
            state.message.clear();
        });
        Ok(Response::Ok)
    }

    async fn standalone_down(&mut self) -> ApiResult {
        if self.pairing.is_some() {
            self.cancel_standalone_pair()
                .await
                .map_err(failed("could not stop pairing"))?;
            return Ok(Response::Ok);
        }
        let previous = self.state.lock().unwrap().stage.clone();
        if previous == Stage::Down {
            return Ok(Response::Ok);
        }
        if self.client.is_none() {
            return Err(error(Code::NotRunning, "the node is not running"));
        }
        self.change(|state| state.stage = Stage::Starting);
        let client = self
            .take_standalone_client()
            .expect("checked on the controller loop");
        self.stop_session_work().await;
        let retired = Box::pin(client.retire_runtime()).await;
        self.invitation = None;
        let seq = self.links.next_seq().await;
        let mut state = self.state.lock().unwrap();
        self.links.refresh(&mut state.links, seq, None);
        *state = Snapshot {
            stage: Stage::Down,
            links: std::mem::take(&mut state.links),
            ..Snapshot::default()
        };
        #[cfg(windows)]
        if let Some(stream) = &self.desktop_stream {
            stream.seed_view(&mut state.desktop_stream);
        }
        retired.map_err(failed("could not completely stop the node"))?;
        Ok(Response::Ok)
    }

    async fn standalone_join(
        &mut self,
        credential: &str,
        alias: Option<DeviceAlias>,
        precode: bool,
    ) -> ApiResult {
        if !precode && let Ok(invitation) = GuestInvitation::decode(credential.as_bytes()) {
            if alias.is_some() {
                return Err(error(
                    Code::InvalidArgument,
                    "the native guest join does not accept a device alias",
                ));
            }
            self.change(|state| state.stage = Stage::Starting);
            let result = Box::pin(NativeClient::join_guest(
                &self.path,
                &invitation,
                Ipv4Addr::UNSPECIFIED,
            ))
            .await;
            self.install(result)
                .map_err(failed("could not initialize the node"))?;
        } else {
            let invitation = ClientInvitation::decode(credential.as_bytes())
                .map_err(|_| error(Code::InvalidArgument, "invalid invitation"))?;
            if precode
                && !invitation
                    .precode_bytes()
                    .is_ok_and(|bytes| bytes.is_some())
            {
                return Err(error(
                    Code::InvalidArgument,
                    "invitation does not match the selected join mode",
                ));
            }
            Box::pin(self.join_standalone(invitation, alias.as_ref()))
                .await
                .map_err(failed("could not initialize the node"))?;
        }
        Ok(Response::Ok)
    }

    fn require_idle(&self) -> Result<(), Response> {
        if self.pairing.is_some() || self.require_new().is_err() {
            return Err(error(
                Code::Conflict,
                "the node already exists or is pairing",
            ));
        }
        Ok(())
    }

    fn local_api_client(&self) -> Result<&NativeClient, Response> {
        self.client().map_err(|_| {
            if self.state.lock().unwrap().stage == Stage::Down {
                error(Code::NotRunning, "the node is down; run Up to resume it")
            } else {
                error(Code::Unconfigured, "the node is not configured")
            }
        })
    }
}

fn parse_alias(alias: Option<&str>) -> Result<Option<DeviceAlias>, Response> {
    alias
        .map(DeviceAlias::new)
        .transpose()
        .map_err(|_| error(Code::InvalidArgument, "invalid device alias"))
}

fn file_decision(result: Result<bool, ClientError>) -> ApiResult {
    if result.map_err(failed("could not update the file transfer"))? {
        Ok(Response::Ok)
    } else {
        Err(error(
            Code::Conflict,
            "file task is not awaiting that action",
        ))
    }
}

fn error(code: Code, message: &'static str) -> Response {
    Response::Error {
        code,
        message: message.to_owned(),
    }
}

fn failed(message: &'static str) -> impl FnOnce(ClientError) -> Response {
    move |_| error(Code::Internal, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::WorkerOptions;
    use miocube_types::host_ipc::{LocalApiAccessTier, LocalApiHostMode};
    use miopunch_native_probe::{
        local_api::{LocalApiConnectionContext, LocalApiServer},
        windows_service::leases::LeaseRegistry,
    };
    use std::{path::PathBuf, time::Duration};

    fn fixture(name: &str) -> (PathBuf, Controller) {
        let base = std::env::temp_dir().join(format!(
            "miocube-nsh-standalone-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let (selection_tx, _) = mpsc::unbounded_channel();
        let node = Controller::new(
            base.clone(),
            WorkerOptions {
                standalone_only: true,
                ..Default::default()
            },
            Arc::new(Mutex::new(Snapshot::default())),
            #[cfg(windows)]
            crate::node::ActiveClient::default(),
            selection_tx,
        );
        (base, node)
    }

    fn api(base: &std::path::Path, host: Arc<StandaloneHost>) -> LocalApiServer {
        LocalApiServer::new_unconfigured(
            base.to_owned(),
            LocalApiHostMode::Standalone,
            None,
            LeaseRegistry::new(),
        )
        .with_host_hooks(host)
    }

    fn admin() -> LocalApiConnectionContext {
        LocalApiConnectionContext {
            tier: LocalApiAccessTier::Admin,
            caller_id: "standalone-owner".into(),
            transport_label: "test".into(),
        }
    }

    async fn dispatch(
        node: &mut Controller,
        api: &LocalApiServer,
        calls: &mut mpsc::Receiver<StandaloneCall>,
        request: Request,
    ) -> Response {
        let context = admin();
        let (response, ()) = tokio::time::timeout(Duration::from_secs(15), async {
            tokio::join!(api.handle_request(&context, request), async {
                node.serve_standalone_call(calls.recv().await.unwrap())
                    .await;
            })
        })
        .await
        .expect("LocalAPI dispatch and NSH worker must complete together");
        response
    }

    #[tokio::test]
    async fn cli_down_and_up_replace_the_client_seen_by_nsh() {
        let (base, mut node) = fixture("cli-cycle");
        node.open().await.unwrap();
        let (host, mut calls) = node.bind_standalone_api();
        let api = api(&base, host.clone());
        let response = dispatch(&mut node, &api, &mut calls, Request::Init { alias: None }).await;
        assert!(matches!(response, Response::Ok), "{response:?}");
        assert_eq!(node.state.lock().unwrap().stage, Stage::Recovery);
        let response = dispatch(
            &mut node,
            &api,
            &mut calls,
            Request::AcknowledgeRecoverySaved,
        )
        .await;
        assert!(matches!(response, Response::Ok), "{response:?}");
        assert_eq!(node.state.lock().unwrap().stage, Stage::Ready);
        let LocalApiHostNode::Running(first) = host.node() else {
            panic!("no CLI client")
        };
        let identity = first.client.address().id;
        let cursor = first.client.state_snapshot().await.unwrap().cursor;
        assert!(Arc::ptr_eq(node.client.as_ref().unwrap(), &first.client));

        assert!(matches!(
            dispatch(&mut node, &api, &mut calls, Request::Down).await,
            Response::Ok
        ));
        assert_eq!(node.state.lock().unwrap().stage, Stage::Down);
        assert!(node.client().is_err());
        assert!(first.cancel.is_cancelled());
        let retired =
            tokio::time::timeout(Duration::from_secs(1), first.client.observe_state(cursor))
                .await
                .expect(
                    "retirement must stop the previous runtime, even with a retained reference",
                );
        assert_eq!(retired.err().unwrap().to_string(), "client closed");
        #[cfg(windows)]
        assert!(
            node.active_client
                .lock()
                .unwrap()
                .client
                .upgrade()
                .is_none()
        );
        let Response::Status { snapshot } = api.handle_request(&admin(), Request::Status).await
        else {
            panic!("expected CLI status")
        };
        assert_eq!(snapshot.stage, ApiStage::Down);

        assert!(matches!(
            dispatch(&mut node, &api, &mut calls, Request::Up).await,
            Response::Ok
        ));
        let LocalApiHostNode::Running(second) = host.node() else {
            panic!("no replacement client")
        };
        assert!(!Arc::ptr_eq(&first.client, &second.client));
        assert_eq!(second.client.address().id, identity);
        assert!(!second.cancel.is_cancelled());
        assert!(Arc::ptr_eq(node.client.as_ref().unwrap(), &second.client));
        assert_eq!(node.state.lock().unwrap().stage, Stage::Ready);
        #[cfg(windows)]
        assert!(Arc::ptr_eq(
            &node.active_client.lock().unwrap().client.upgrade().unwrap(),
            &second.client
        ));
        drop(first);
        drop(second);

        node.close().await.unwrap();
        drop(node);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn cli_pairing_and_nsh_cancel_use_the_same_state() {
        let (base, mut node) = fixture("cli-pairing");
        node.open().await.unwrap();
        let (host, mut calls) = node.bind_standalone_api();
        let api = api(&base, host.clone());
        let response = dispatch(
            &mut node,
            &api,
            &mut calls,
            Request::PairStart { alias: None },
        )
        .await;
        let Response::PairingStarted { pairing_text } = response else {
            panic!("expected pairing code, got {response:?}")
        };
        assert_eq!(node.state.lock().unwrap().code, pairing_text.as_str());
        assert!(matches!(
            host.node(),
            LocalApiHostNode::Inactive(ApiStage::Pairing)
        ));
        assert!(matches!(
            dispatch(&mut node, &api, &mut calls, Request::Up).await,
            Response::Error {
                code: Code::Conflict,
                ..
            }
        ));
        node.perform(Action::CancelPair).await.unwrap();
        assert!(node.pairing.is_none());
        assert_eq!(node.state.lock().unwrap().stage, Stage::New);
        assert!(matches!(
            host.node(),
            LocalApiHostNode::Inactive(ApiStage::Unconfigured)
        ));

        node.close().await.unwrap();
        drop(node);
        std::fs::remove_dir_all(base).unwrap();
    }
}

//! Standalone native commands and the desktop companion's LocalAPI adapter.

#[cfg(any(windows, test))]
use super::Controller;
use crate::node::{Action, virtual_network_key};
#[cfg(any(windows, test))]
use crate::node::{Snapshot, Stage};
#[cfg(any(windows, test))]
use miocube_native::{
    local_api::{
        LocalApiError, LocalApiFileOperation, LocalApiHostFuture, LocalApiHostHooks,
        LocalApiHostNode, LocalApiLiveClient, leave_network,
    },
    native_client::{ClientInvitation, DeviceAlias},
    service_policy::{GuestInvitation, GuestPhase, Service},
    windows_service::user_bridge::UserBridgeCancellationToken as CancellationToken,
};
use miocube_native::{
    native_client::{ClientError, NativeClient},
    protocol_types::verifying_key,
};
#[cfg(any(windows, test))]
use miocube_types::host_ipc::{
    FileTaskStatusDto, LocalApiErrorCode as Code, LocalApiRequest as Request,
    LocalApiResponse as Response, LocalApiStage as ApiStage, NodeRunId,
};
#[cfg(not(target_os = "android"))]
use miocube_types::virtual_network::VirtualNetworkStatusDto;
use miocube_types::{VerifyingKeyId, virtual_network::VirtualNetworkAclSnapshotDto};
#[cfg(any(windows, test))]
use std::{
    net::Ipv4Addr,
    sync::{Arc, Mutex, Weak},
};
#[cfg(any(windows, test))]
use tokio::sync::{mpsc, oneshot};

#[cfg(not(target_os = "android"))]
pub(super) async fn virtual_network_status(
    client: &NativeClient,
) -> Result<VirtualNetworkStatusDto, ClientError> {
    Ok(client.virtual_network_status().await)
}

pub(super) async fn set_notifications(
    client: &NativeClient,
    enabled: bool,
) -> Result<(), ClientError> {
    if enabled {
        client.enable_notifications().await
    } else {
        client.disable_notifications().await
    }
}

pub(super) async fn virtual_network_acl(
    client: &NativeClient,
    provider: Option<VerifyingKeyId>,
) -> Result<VirtualNetworkAclSnapshotDto, ClientError> {
    client
        .get_virtual_network_acl(provider.map(verifying_key).transpose()?)
        .await
}

pub(super) async fn perform_virtual_network(
    client: &NativeClient,
    action: Action,
) -> Result<(), ClientError> {
    match action {
        Action::RefreshVirtualNetwork | Action::RefreshVirtualNetworkAcl { .. } => {}
        Action::SetVirtualNetworkEnabled(enabled) => {
            Box::pin(client.set_virtual_network_enabled(enabled)).await?;
        }
        Action::SetVirtualNetworkPool {
            ipv4_cidr,
            ipv6_ula,
        } => {
            Box::pin(client.set_virtual_network_pool(ipv4_cidr, ipv6_ula)).await?;
        }
        Action::ClaimVirtualIpConflict { ipv4, ipv6 } => {
            let ipv4 = ipv4
                .map(|address| address.parse())
                .transpose()
                .map_err(|_| "IPv4 地址格式无效。")?;
            let ipv6 = ipv6
                .map(|address| address.parse())
                .transpose()
                .map_err(|_| "IPv6 地址格式无效。")?;
            Box::pin(client.claim_virtual_network_conflict_ip(ipv4, ipv6)).await?;
        }
        #[cfg(target_os = "android")]
        Action::ReconfirmSubnetRoute {
            selection,
            offer_id,
        } => {
            Box::pin(client.reconfirm_selected_subnet(selection, offer_id)).await?;
        }
        Action::AdvertiseSubnetRoute {
            #[cfg(target_os = "android")]
            selection,
            cidr,
            route_id,
            label,
            backup_for,
            auto_approve,
            initial_rules,
        } => {
            #[cfg(target_os = "android")]
            let offer_id = Box::pin(client.advertise_selected_subnet(
                selection,
                cidr,
                label,
                route_id,
                backup_for.clone(),
            ))
            .await?;
            #[cfg(not(target_os = "android"))]
            let offer_id = Box::pin(client.advertise_virtual_network_offer(
                cidr,
                label,
                route_id,
                backup_for.clone(),
            ))
            .await?;
            if auto_approve {
                let (approved_route_id, _) = Box::pin(client.approve_virtual_network_offer(
                    *offer_id.as_bytes(),
                    backup_for,
                    None,
                ))
                .await?;
                for rule in initial_rules {
                    let crate::node::InitialSubnetRuleSpec {
                        peers,
                        sub_prefix,
                        selector,
                        effect,
                    } = rule;
                    super::apply_peer_rules(peers, |peer| {
                        let (route_id, sub_prefix, selector) = (
                            approved_route_id.clone(),
                            sub_prefix.clone(),
                            selector.clone(),
                        );
                        async move {
                            Box::pin(client.update_subnet_rule(
                                None,
                                route_id,
                                verifying_key(peer)?,
                                sub_prefix,
                                selector,
                                Some(effect),
                            ))
                            .await?;
                            Ok(())
                        }
                    })
                    .await?;
                }
            }
        }
        Action::WithdrawSubnetRoute { offer_id } => {
            Box::pin(client.withdraw_virtual_network_offer(*offer_id.as_bytes())).await?;
        }
        Action::ApproveSubnetRoute {
            offer_id,
            provider,
            route_id,
            priority,
            initial_rules,
        } => {
            let (approved_route_id, _) = Box::pin(client.approve_virtual_network_offer(
                *offer_id.as_bytes(),
                route_id,
                priority,
            ))
            .await?;
            if !initial_rules.is_empty() {
                let provider = provider.map(verifying_key).transpose()?;
                for rule in initial_rules {
                    let crate::node::InitialSubnetRuleSpec {
                        peers,
                        sub_prefix,
                        selector,
                        effect,
                    } = rule;
                    super::apply_peer_rules(peers, |peer| {
                        let (route_id, sub_prefix, selector) = (
                            approved_route_id.clone(),
                            sub_prefix.clone(),
                            selector.clone(),
                        );
                        async move {
                            Box::pin(client.update_subnet_rule(
                                provider,
                                route_id,
                                verifying_key(peer)?,
                                sub_prefix,
                                selector,
                                Some(effect),
                            ))
                            .await?;
                            Ok(())
                        }
                    })
                    .await?;
                }
            }
        }
        Action::RevokeSubnetRoute { offer_id } => {
            Box::pin(client.revoke_virtual_network_offer(*offer_id.as_bytes())).await?;
        }
        Action::AcceptSubnetRoute {
            route_id,
            mode,
            preferred_provider,
        } => {
            let preferred_provider = preferred_provider
                .as_deref()
                .map(virtual_network_key)
                .transpose()?
                .map(verifying_key)
                .transpose()?;
            Box::pin(client.accept_virtual_network_route(route_id, mode, preferred_provider))
                .await?;
        }
        Action::UnacceptSubnetRoute { route_id } => {
            Box::pin(client.unaccept_virtual_network_route_view(route_id)).await?;
        }
        Action::SetVirtualIpRule {
            provider,
            peers,
            selector,
            effect,
        } => {
            let provider = provider.map(verifying_key).transpose()?;
            super::apply_peer_rules(peers, |peer| {
                let selector = selector.clone();
                async move {
                    Box::pin(client.update_virtual_ip_rule(
                        provider,
                        verifying_key(peer)?,
                        selector,
                        effect,
                    ))
                    .await?;
                    Ok(())
                }
            })
            .await?;
        }
        Action::SetSubnetRule {
            provider,
            route_id,
            peers,
            sub_prefix,
            selector,
            effect,
        } => {
            let provider = provider.map(verifying_key).transpose()?;
            super::apply_peer_rules(peers, |peer| {
                let (route_id, sub_prefix, selector) =
                    (route_id.clone(), sub_prefix.clone(), selector.clone());
                async move {
                    Box::pin(client.update_subnet_rule(
                        provider,
                        route_id,
                        verifying_key(peer)?,
                        sub_prefix,
                        selector,
                        effect,
                    ))
                    .await?;
                    Ok(())
                }
            })
            .await?;
        }
        _ => unreachable!("non-virtual-network action"),
    }
    Ok(())
}

#[cfg(any(windows, test))]
pub(in super::super) struct StandaloneHost {
    calls: mpsc::Sender<StandaloneCall>,
    view: Arc<Mutex<Snapshot>>,
    // Only the controller owns the published client. Requests can borrow a
    // generation, with a token that is revoked before its runtime retires.
    live: Mutex<Option<(Weak<NativeClient>, NodeRunId, CancellationToken)>>,
}

#[cfg(any(windows, test))]
pub(in super::super) struct StandaloneCall {
    operation: Operation,
    reply: oneshot::Sender<Response>,
}

#[cfg(any(windows, test))]
enum Operation {
    Request(Request),
    SetService(Service, bool),
    CleanupPartial(String),
}

#[cfg(any(windows, test))]
impl StandaloneHost {
    pub(super) fn publish(&self, client: &Arc<NativeClient>, run_id: NodeRunId) {
        let previous = self.live.lock().unwrap().replace((
            Arc::downgrade(client),
            run_id,
            CancellationToken::new(),
        ));
        debug_assert!(previous.is_none(), "retire before replacing the client");
    }

    pub(super) fn unpublish(&self) {
        if let Some((_, _, cancel)) = self.live.lock().unwrap().take() {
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

#[cfg(any(windows, test))]
impl LocalApiHostHooks for StandaloneHost {
    fn node(&self) -> LocalApiHostNode {
        let live = self.live.lock().unwrap();
        if let Some((client, run_id, cancel)) = live.as_ref()
            && let Some(client) = client.upgrade()
        {
            return LocalApiHostNode::Running(LocalApiLiveClient {
                run_id: *run_id,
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
            LocalApiFileOperation::Abandon(task) => Request::FileAbandon {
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

#[cfg(any(windows, test))]
type ApiResult = Result<Response, Response>;

#[cfg(any(windows, test))]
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
            host.publish(client, self.run_id.expect("installed standalone node"));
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
        if self.standalone_host.is_none()
            || self.invitation.is_some()
            || self.sync_job.as_ref().is_some_and(|job| !job.is_finished())
        {
            return;
        }
        let Some(client) = self.client.as_ref() else {
            return;
        };
        if !matches!(
            client.local_guest_status().await,
            Ok(Some(guest)) if guest.phase == GuestPhase::Pending
        ) {
            return;
        }
        let client = client.clone();
        self.sync_job = Some(tokio::spawn(async move {
            let _ = Box::pin(client.redeem_guest()).await;
        }));
    }

    async fn standalone_request(&mut self, request: &Request) -> ApiResult {
        match request {
            Request::Up => self.standalone_up().await,
            Request::Down => self.standalone_down().await,
            Request::Init { alias } => {
                self.require_idle().await?;
                Box::pin(self.create_standalone(parse_alias(alias.as_deref())?.as_ref(), None))
                    .await
                    .map_err(failed("could not initialize the node"))?;
                Ok(Response::Ok)
            }
            Request::Join {
                credential,
                alias,
                precode,
            } => {
                self.require_idle().await?;
                let alias = parse_alias(alias.as_deref())?;
                self.standalone_join(credential.as_str().trim(), alias, *precode)
                    .await
            }
            Request::PairStart { alias } => {
                let alias = parse_alias(alias.as_deref())?;
                let code = if let Some(pairing) = &self.pairing {
                    pairing
                        .information_snapshot()
                        .and_then(|info| info.text())
                        .map_err(|_| {
                            error(Code::Internal, "could not refresh pairing information")
                        })?
                } else {
                    self.require_idle().await?;
                    Box::pin(self.pair_standalone(alias))
                        .await
                        .map_err(failed("could not start pairing"))?
                };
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
                Box::pin(leave_network(self.local_api_client()?, *confirm))
                    .await
                    .map_err(Response::from)
            }
            Request::RecordRecoveryCardDelivery { origin } => {
                self.local_api_client()?
                    .record_recovery_file_delivery(*origin)
                    .await
                    .map_err(LocalApiError::recovery_save)?;
                Ok(Response::Ok)
            }
            Request::AcknowledgeRecoverySaved => {
                self.local_api_client()?;
                Box::pin(self.perform(Action::RecoverySaved))
                    .await
                    .map_err(LocalApiError::recovery_save)?;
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
            Request::FileAbandon { task_id } => {
                super::host_features::abandon_file(self.local_api_client()?, task_id)
                    .map_err(Response::from)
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
            Service::Notifications => {
                set_notifications(self.local_api_client()?, enabled)
                    .await
                    .map_err(failed("could not change notification sync"))?;
                return Ok(Response::Ok);
            }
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
                .await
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

    async fn require_idle(&mut self) -> Result<(), Response> {
        if self.pairing.is_some() || self.require_new().await.is_err() {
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

#[cfg(any(windows, test))]
fn parse_alias(alias: Option<&str>) -> Result<Option<DeviceAlias>, Response> {
    alias
        .map(DeviceAlias::new)
        .transpose()
        .map_err(|_| error(Code::InvalidArgument, "invalid device alias"))
}

#[cfg(any(windows, test))]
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

#[cfg(any(windows, test))]
fn error(code: Code, message: &'static str) -> Response {
    Response::Error {
        code,
        message: message.to_owned(),
    }
}

#[cfg(any(windows, test))]
fn failed(message: &'static str) -> impl FnOnce(ClientError) -> Response {
    move |_| error(Code::Internal, message)
}

#[cfg(all(test, not(target_os = "android")))]
mod tests {
    use super::*;
    use crate::node::WorkerOptions;
    use miocube_native::{
        local_api::{LocalApiConnectionContext, LocalApiServer},
        windows_service::leases::LeaseRegistry,
    };
    use miocube_types::host_ipc::{LocalApiAccessTier, LocalApiHostMode};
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
    async fn standalone_and_conn1_follow_the_same_guest_until_end_or_expiry() {
        use miocube_native::{
            desktop_stream::SasDispatcher,
            resources::{ResourceConfig, ResourceTable},
            service_policy::{ServiceRule, now},
            windows_service::{
                AgentBridgeHub,
                config::ServiceConfig,
                user_bridge::{ServiceLinkLog, UserBridgeHub},
            },
        };
        use miocube_types::{
            desktop_stream::CtrlAltDelOutcome,
            host_ipc::{GuestDepartureTarget, ServiceNodeStage, UserControlResponse},
        };

        struct NoopSas;
        impl SasDispatcher for NoopSas {
            fn send_ctrl_alt_del(&self) -> (CtrlAltDelOutcome, Option<String>) {
                (CtrlAltDelOutcome::Unavailable, None)
            }
        }

        for terminal in [GuestPhase::Ended, GuestPhase::Expired] {
            let (base, mut standalone) = fixture(&format!("guest-{terminal:?}"));
            let (companion_base, mut companion) = fixture(&format!("companion-{terminal:?}"));
            let resources = ResourceConfig::with_defaults(ResourceTable {
                revision: 2,
                resources: Vec::new(),
            });
            let issuer = NativeClient::create_with_resources(
                base.join("issuer"),
                Ipv4Addr::LOCALHOST,
                resources.clone(),
            )
            .await
            .unwrap();
            issuer
                .export_recovery_card(Some("test passphrase"))
                .await
                .unwrap();
            issuer.acknowledge_recovery_saved().await.unwrap();
            issuer
                .set_service_rule(
                    issuer.status().await.node.node_id,
                    Service::Files,
                    None,
                    ServiceRule {
                        guests: true,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();

            // Only the standalone controller advances the shared guest. The
            // companion polls the real Session 0 snapshot over its duplex pipe.
            let node_work = CancellationToken::new();
            node_work.cancel();
            let hub = UserBridgeHub::with_service_node_host(
                ServiceConfig::new(Some("MioCubeGuestStageTest".into()), Some(base.clone()))
                    .unwrap(),
                AgentBridgeHub::new(Arc::new(NoopSas)),
                LeaseRegistry::new(),
                ServiceLinkLog::Inactive,
                node_work,
            );
            let host = hub.service_node_host().unwrap();
            let conn = CancellationToken::new();
            let (control, server) = hub
                .connect_control_duplex(5103, 1, conn.clone())
                .await
                .unwrap();
            companion.attach_control(Arc::new(control));
            let expires = now()
                + if terminal == GuestPhase::Expired {
                    15
                } else {
                    300
                };
            let invite = issuer.issue_guest(issuer.address(), expires).await.unwrap();
            let guest = Arc::new(
                NativeClient::join_guest_with_resources(
                    base.join("node"),
                    &invite,
                    Ipv4Addr::LOCALHOST,
                    resources,
                )
                .await
                .unwrap(),
            );
            host.set_external_client(Some(guest.clone())).await;
            standalone.attach_client(guest.clone());
            let (standalone_host, mut calls) = standalone.bind_standalone_api();
            let api = api(&base, standalone_host);

            for (phase, page) in [
                (GuestPhase::Pending, Stage::Contacting),
                (GuestPhase::Active, Stage::Ready),
                (terminal, Stage::GuestEnded),
                (terminal, Stage::GuestEnded),
            ] {
                assert_eq!(
                    guest.local_guest_status().await.unwrap().unwrap().phase,
                    phase
                );
                Box::pin(standalone.refresh()).await;
                companion.refresh().await;
                let response = companion.poll.wait().await;
                assert!(matches!(
                    &response,
                    Ok((UserControlResponse::UiSnapshot { snapshot }, None, _))
                        if snapshot.stage == ServiceNodeStage::Guest(phase)
                ));
                companion.finish_poll(response).await;
                for view in [&standalone.state, &companion.state] {
                    let view = view.lock().unwrap();
                    assert!(view.guest_mode);
                    assert_eq!(view.stage, page);
                }

                Box::pin(companion.advance()).await;
                assert!(companion.sync_job.is_none());
                Box::pin(standalone.advance()).await;
                let redeem = standalone.sync_job.take();
                assert_eq!(redeem.is_some(), phase == GuestPhase::Pending);
                if let Some(redeem) = redeem {
                    tokio::time::timeout(Duration::from_secs(12), redeem)
                        .await
                        .unwrap()
                        .unwrap();
                }
                if phase == GuestPhase::Active {
                    if terminal == GuestPhase::Ended {
                        let response = dispatch(
                            &mut standalone,
                            &api,
                            &mut calls,
                            Request::LeaveNetwork { confirm: true },
                        )
                        .await;
                        let Response::GuestEnded(receipt) = response else {
                            panic!("expected guest departure, got {response:?}");
                        };
                        assert!(receipt.ended_locally);
                        assert_eq!(receipt.delivery.len(), 1);
                        let peer = &receipt.delivery[0];
                        assert_eq!(peer.target, GuestDepartureTarget::IssuerAndProvider);
                        assert_eq!(
                            peer.node,
                            miocube_native::protocol_types::node_id(issuer.address().id)
                        );
                        assert!(peer.saved);
                    } else {
                        let deadline = std::time::UNIX_EPOCH + Duration::from_secs(expires);
                        tokio::time::sleep(
                            deadline
                                .duration_since(std::time::SystemTime::now())
                                .unwrap_or_default(),
                        )
                        .await;
                    }
                }
            }

            conn.cancel();
            server.await.unwrap().unwrap();
            drop(companion);
            drop(standalone);
            drop(guest);
            host.shutdown().await;
            issuer.close().await.unwrap();
            std::fs::remove_dir_all(base).unwrap();
            if companion_base.exists() {
                std::fs::remove_dir_all(companion_base).unwrap();
            }
        }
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
        assert!(matches!(
            response,
            Response::Error {
                code: Code::Conflict,
                ..
            }
        ));
        assert_eq!(node.state.lock().unwrap().stage, Stage::Recovery);
        let Response::RecoveryCard { card_text, origin } = api
            .handle_request(
                &admin(),
                Request::RecoveryCardExport {
                    passphrase: "standalone-test-passphrase".to_owned().into(),
                },
            )
            .await
        else {
            panic!("expected encrypted recovery card")
        };
        miocube_native::windows_service::user_bridge::write_recovery_card_file(
            &base.join("card"),
            &card_text,
        )
        .unwrap();
        let response = dispatch(
            &mut node,
            &api,
            &mut calls,
            Request::RecordRecoveryCardDelivery { origin },
        )
        .await;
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
        assert_eq!(node.run_id, Some(first.run_id));
        let Response::Status { snapshot } = api.handle_request(&admin(), Request::Status).await
        else {
            panic!("expected running status")
        };
        assert_eq!(snapshot.run_id, Some(first.run_id));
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
        assert!(snapshot.run_id.is_none());

        assert!(matches!(
            dispatch(&mut node, &api, &mut calls, Request::Up).await,
            Response::Ok
        ));
        let LocalApiHostNode::Running(second) = host.node() else {
            panic!("no replacement client")
        };
        assert!(!Arc::ptr_eq(&first.client, &second.client));
        assert_eq!(second.client.address().id, identity);
        assert_ne!(second.run_id, first.run_id);
        assert_eq!(node.run_id, Some(second.run_id));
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
    async fn ui_pause_netcheck_and_resume_do_not_require_the_cli_listener() {
        let (base, mut node) = fixture("ui-cycle");
        node.open().await.unwrap();
        node.create_standalone(None, None).await.unwrap();
        let identity = node.client().unwrap().address().id;

        node.perform(Action::PauseNetwork).await.unwrap();
        assert_eq!(node.state.lock().unwrap().stage, Stage::Down);
        assert!(node.state.lock().unwrap().network_paused);
        assert!(node.client().is_err());

        node.perform(Action::RunNetcheck).await.unwrap();
        assert!(matches!(
            node.state.lock().unwrap().netcheck,
            crate::node::NetcheckState::Running
        ));
        let result = node.features.wait().await;
        node.finish_feature(result);
        assert!(matches!(
            &node.state.lock().unwrap().netcheck,
            crate::node::NetcheckState::Ready(report)
                if report.relays.is_empty() && !report.udp_available && report.diagnostics_redacted
        ));

        node.perform(Action::ResumeNetwork).await.unwrap();
        node.refresh().await;
        assert!(!node.state.lock().unwrap().network_paused);
        assert_eq!(node.client().unwrap().address().id, identity);
        let client = node.client().unwrap();
        client.mark_recovery_exported().await.unwrap();
        client.acknowledge_recovery_saved().await.unwrap();
        node.perform(Action::CreatePrecode {
            note: None,
            ttl_secs: 300,
            max_uses: 1,
        })
        .await
        .unwrap();
        let receipt = node.state.lock().unwrap().one_shot_secret.clone().unwrap();
        assert_eq!(receipt.kind, crate::node::OneShotSecretKind::Precode);
        node.perform(Action::ClearOneShotSecret).await.unwrap();
        assert!(node.state.lock().unwrap().one_shot_secret.is_none());
        assert!(
            receipt.take().is_none(),
            "clear also invalidates older snapshot clones"
        );

        node.refresh().await;
        let result = node.features.wait().await;
        node.finish_feature(result);
        assert_eq!(
            node.state.lock().unwrap().precodes.as_ref().unwrap()[0].id,
            receipt.id
        );
        node.perform(Action::RevokePrecode { id: receipt.id })
            .await
            .unwrap();
        assert!(node.state.lock().unwrap().precodes.is_none());
        node.refresh().await;
        let result = node.features.wait().await;
        node.finish_feature(result);
        let rows = node.state.lock().unwrap().precodes.clone().unwrap();
        assert_eq!(
            rows[0].state,
            miocube_types::host_ipc::PrecodeState::Revoked
        );

        node.close().await.unwrap();
        drop(node);
        std::fs::remove_dir_all(base).unwrap();
    }

    async fn deliver_before_activation(base: &std::path::Path, node: &Controller) -> NativeClient {
        let issuer = NativeClient::create_with_resources(
            base.join("issuer"),
            Ipv4Addr::UNSPECIFIED,
            miocube_native::resources::ResourceConfig {
                replacement: Some(Vec::new()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        issuer.mark_recovery_exported().await.unwrap();
        issuer.acknowledge_recovery_saved().await.unwrap();
        let pairing = node.pairing.as_ref().unwrap();
        let completion = pairing.completion();
        issuer
            .deliver_invitation(
                &pairing.information_snapshot().unwrap(),
                &issuer.invitation().await.unwrap(),
            )
            .await
            .unwrap();
        assert!(completion.await.unwrap().matches(pairing));
        issuer
    }

    #[tokio::test]
    async fn standalone_pair_retirement_without_a_cli_listener_never_forgets_a_saved_node() {
        for failed in [false, true] {
            let (base, mut node) = fixture(if failed { "pair-open" } else { "pair-cancel" });
            node.open().await.unwrap();
            node.perform(Action::Pair(String::new())).await.unwrap();
            let issuer = deliver_before_activation(&base, &node).await;
            let id = node.pairing.as_ref().unwrap().information().receiver();
            if failed {
                let key = node.path.join("node.key");
                let held = base.join("held-key");
                std::fs::rename(&key, &held).unwrap();
                Box::pin(node.advance()).await;
                std::fs::rename(held, key).unwrap();
            } else {
                node.perform(Action::CancelPair).await.unwrap();
            }
            {
                let state = node.state.lock().unwrap();
                assert_eq!(state.stage, Stage::Down);
                assert!(state.network_paused && state.code.is_empty());
                assert_eq!(state.last_error.is_some(), failed);
            }
            node.perform(Action::ResumeNetwork).await.unwrap();
            assert_eq!(node.client().unwrap().address().id, id);
            Box::pin(node.advance()).await;
            node.refresh().await;
            assert_eq!(node.state.lock().unwrap().stage, Stage::AwaitingApproval);
            node.close().await.unwrap();
            issuer.close().await.unwrap();
            drop(node);
            std::fs::remove_dir_all(base).unwrap();
        }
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
        assert!(node.state.lock().unwrap().code.is_empty());

        node.perform(Action::Pair(String::new())).await.unwrap();
        let issuer = deliver_before_activation(&base, &node).await;
        let id = node.pairing.as_ref().unwrap().information().receiver();
        assert!(matches!(
            dispatch(&mut node, &api, &mut calls, Request::PairCancel).await,
            Response::Ok
        ));
        {
            let view = node.state.lock().unwrap();
            assert!(view.code.is_empty() && view.network_paused);
            assert_eq!(view.stage, Stage::Down);
        }
        let Response::Status { snapshot } = api.handle_request(&admin(), Request::Status).await
        else {
            panic!("expected independent CLI status")
        };
        assert_eq!(snapshot.stage, ApiStage::Down);
        assert!(matches!(
            dispatch(&mut node, &api, &mut calls, Request::Up).await,
            Response::Ok
        ));
        Box::pin(node.advance()).await;
        node.refresh().await;
        let Response::Status { snapshot } = api.handle_request(&admin(), Request::Status).await
        else {
            panic!("expected resumed CLI status")
        };
        assert_eq!(snapshot.node_id.unwrap().as_bytes(), id.as_bytes());
        assert_eq!(snapshot.stage, ApiStage::WaitingApproval);
        assert_eq!(node.state.lock().unwrap().stage, Stage::AwaitingApproval);
        assert_eq!(issuer.requests().await.unwrap().len(), 1);
        issuer.close().await.unwrap();
        node.close().await.unwrap();
        drop(node);
        std::fs::remove_dir_all(base).unwrap();
    }
}

use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
};

use iroh::{EndpointAddr, EndpointId};
use miocube_core::virtual_network::{
    acl_conntrack::SelectorError,
    ip_pool::{CidrError, PoolError},
};
use miocube_types::virtual_network::{SubnetAcceptMode, VirtualNetworkStatusDto};
use p2panda_core::{Hash, VerifyingKey};
use sqlx::Row;
use tokio::sync::mpsc;

use crate::{
    daily_management::ManagementAction,
    device_operation::DeviceAction,
    forwarding::{Protocol, ServeRuleError},
    manual_admission::{AdmissionRequest, ManualAdmissionError},
    native_client::{DeviceAlias, ViewScope},
    native_forwarding::ServeEdit,
    native_link_throughput::{LinkThroughputMode, LinkThroughputResult, LinkThroughputSample},
    protocol_types::{digest, join_request_dto, member_role},
    service_policy::{self, PolicyError, Service},
    virtual_network::VirtualNetworkError,
};

use super::*;

const ACL_SERVICES: [(AclService, Service); 9] = [
    (AclService::Files, Service::Files),
    (AclService::Clipboard, Service::Clipboard),
    (AclService::TcpForward, Service::TcpForward),
    (AclService::UdpForward, Service::UdpForward),
    (AclService::Web, Service::Web),
    (AclService::Terminal, Service::Terminal),
    (AclService::DesktopInput, Service::DesktopInput),
    (AclService::DesktopStream, Service::DesktopStream),
    (AclService::Notifications, Service::Notifications),
];

pub use crate::netcheck::run_host_netcheck;

impl LocalApiServer {
    pub(super) async fn dispatch(
        &self,
        grant: Grant,
        request_id: u64,
        events: Option<&mpsc::Sender<LocalApiEvent>>,
    ) -> ApiResult {
        let Grant { tier, request } = grant;
        let request = &request;
        if let Some(hooks) = &self.host_hooks {
            match request {
                // Read the host's listener without taking the lifecycle write lock.
                Request::PairCurrent => return Ok(hooks.clone().lifecycle(request).await),
                Request::Init { .. }
                | Request::Join { .. }
                | Request::RecordRecoveryCardDelivery { .. }
                | Request::AcknowledgeRecoverySaved
                | Request::Up
                | Request::Down
                | Request::PairStart { .. }
                | Request::PairCancel
                | Request::LeaveNetwork { .. } => {
                    let _transition = Exclusive::begin(&self.transition)?;
                    return Ok(hooks.clone().lifecycle(request).await);
                }
                Request::AclSetService { service, enabled } => {
                    let service = parse_service(service)?;
                    if matches!(service, Service::Clipboard | Service::Files) {
                        let _update = Exclusive::begin(&self.serve_update)?;
                        return Ok(hooks.set_service(service, *enabled).await);
                    }
                }
                Request::FilesList => return Ok(hooks.files(LocalApiFileOperation::List).await),
                Request::FileApprove { task_id }
                | Request::FileReject { task_id }
                | Request::FileCancel { task_id }
                | Request::FileAbandon { task_id }
                | Request::FileResume { task_id } => {
                    use LocalApiFileOperation::*;
                    let operation = match request {
                        Request::FileApprove { .. } => Approve(task_id),
                        Request::FileReject { .. } => Reject(task_id),
                        Request::FileCancel { .. } => Cancel(task_id),
                        Request::FileResume { .. } => Resume(task_id),
                        Request::FileAbandon { .. } => Abandon(task_id),
                        _ => unreachable!(),
                    };
                    return Ok(hooks.files(operation).await);
                }
                _ => {}
            }
        }
        match request {
            Request::Ping { seq } => return Ok(Response::Pong { seq: *seq }),
            Request::Status => return Ok(self.status(tier).await),
            Request::PairCurrent => return self.pair_current().await,
            Request::AdminAction {
                action:
                    action @ (LocalApiAdminAction::ReplacementStatus
                    | LocalApiAdminAction::FinalizeReplacement { .. }
                    | LocalApiAdminAction::AbortReplacement { .. }),
            } => return self.replacement_action(action.clone()).await,
            Request::Netcheck => {
                return Ok(Response::Netcheck {
                    report: self
                        .netcheck(unix_diagnostics_only(self.host_mode, tier))
                        .await,
                });
            }
            Request::ExportRedactedLog { max_bytes } => {
                return Ok(self.diagnostic_log(*max_bytes).await);
            }
            Request::OpenArchive { operation, .. } => {
                self.check_archive_support(*operation)?;
                return Err(invalid("node archives require a LocalAPI stream"));
            }
            Request::OpenStream { .. }
            | Request::StreamResize { .. }
            | Request::StreamClose { .. } => {
                return Err(invalid(
                    "stream operations require their dedicated LocalAPI connection",
                ));
            }
            Request::Init { .. }
            | Request::Join { .. }
            | Request::RecordRecoveryCardDelivery { .. }
            | Request::AcknowledgeRecoverySaved
            | Request::Up
            | Request::Down
            | Request::PairStart { .. }
            | Request::PairCancel
            | Request::SetConfig(_) => {
                let _transition = Exclusive::begin(&self.transition)?;
                return match request {
                    Request::Init { .. } | Request::Join { .. } => self.initialize(request).await,
                    Request::RecordRecoveryCardDelivery { origin } => {
                        secrets::record_recovery_delivery(&self.active().await?.client, *origin)
                            .await
                    }
                    Request::AcknowledgeRecoverySaved => {
                        secrets::acknowledge_recovery_saved(&self.active().await?.client).await
                    }
                    Request::Up => self.up().await,
                    Request::Down => self.down().await,
                    Request::PairStart { alias } => self.pair_start(alias).await,
                    Request::PairCancel => self.pair_cancel().await,
                    Request::SetConfig(edit) => match edit {
                        ConfigEdit::SetAlias { alias } => self.set_alias(alias).await,
                        ConfigEdit::UseSystemName {} => {
                            self.active()
                                .await?
                                .client
                                .use_system_device_name()
                                .await
                                .map_err(failed("could not restore the system device name"))?;
                            Ok(Response::Ok)
                        }
                        ConfigEdit::SetOperator { operator } => {
                            self.set_operator(Some(operator)).await
                        }
                        ConfigEdit::ClearOperator {} => self.set_operator(None).await,
                        ConfigEdit::SetPortMapping { upnp, pcp, nat_pmp } => {
                            if upnp.is_none() && pcp.is_none() && nat_pmp.is_none() {
                                return Err(invalid(
                                    "specify at least one port mapping protocol (upnp, pcp, nat_pmp)",
                                ));
                            }
                            self.active()
                                .await?
                                .client
                                .set_port_mapping_and_wait(*upnp, *pcp, *nat_pmp)
                                .await
                                .map_err(failed("could not update port mapping settings"))?;
                            Ok(Response::Ok)
                        }
                    },
                    _ => unreachable!(),
                };
            }
            _ => {}
        }

        let active = self.active().await?;
        let client = &active.client;
        match request {
            Request::Peers => Ok(Response::Peers {
                peers: peers(client).await?,
            }),
            Request::PeerPing { peer, count } => {
                if !(1..=10).contains(count) {
                    return Err(invalid("ping count must be between 1 and 10"));
                }
                let peer = resolve(client, peer).await?;
                let mut replies = Vec::new();
                for _ in 0..*count {
                    let ping = tokio::select! {
                        biased;
                        _ = active.cancel.cancelled() => return Err(error(Code::Cancelled, "the node stopped")),
                        ping = client.ping_member(endpoint(peer)?) => ping,
                    };
                    let mut reply = MemberPingDto::from(&ping);
                    if unix_diagnostics_only(self.host_mode, tier) {
                        reply.session_id = None;
                        if let Some(failure) = &mut reply.failure {
                            failure.reason = "peer ping did not complete".to_owned();
                        }
                    }
                    if let Some(events) = events {
                        let _ = events.try_send(LocalApiEvent::PingReply {
                            request_id,
                            peer,
                            reply: reply.clone(),
                        });
                    }
                    replies.push(reply);
                }
                Ok(Response::PeerPing { peer, replies })
            }
            Request::Links { peer, throughput } => {
                let peer = match peer {
                    Some(peer) => Some(resolve(client, peer).await?),
                    None => None,
                };
                if *throughput {
                    let peer =
                        peer.ok_or_else(|| invalid("a throughput probe requires one peer"))?;
                    let target = endpoint(peer)?;
                    let mode = LinkThroughputMode::Channel1;
                    let report = |sample: LinkThroughputSample| {
                        if let Some(events) = events {
                            let _ = events.try_send(LocalApiEvent::ThroughputSample {
                                request_id,
                                peer,
                                sample: ThroughputSampleDto::from(&sample),
                            });
                        }
                    };
                    let result = match client.reserve_link_throughput(target, mode) {
                        Err(failure) => LinkThroughputResult::failed(mode, failure),
                        Ok(run) => tokio::select! {
                            biased;
                            _ = active.cancel.cancelled() => return Err(error(Code::Cancelled, "the node stopped")),
                            result = run.run_for(Duration::from_secs(8), Duration::from_secs(5), report) => {
                                result.map_err(|_| error(Code::TimedOut, "throughput probe did not finish"))?
                            }
                        },
                    };
                    if let Some(events) = events {
                        let _ = events
                            .send(LocalApiEvent::ThroughputFinished {
                                request_id,
                                peer,
                                result: ThroughputResultDto::from(&result),
                            })
                            .await;
                    }
                }
                let mut links = client.member_links().await;
                if let Some(peer) = peer {
                    links
                        .peers
                        .retain(|entry| entry.peer.as_bytes() == peer.as_bytes());
                }
                Ok(Response::Links {
                    links: MemberLinksDto::from(&links),
                })
            }
            Request::InviteOneTime => {
                let invitation = client
                    .issue_precode(expiry(3600)?, Some(1))
                    .await
                    .map_err(failed("could not create the one-time invitation"))?;
                Ok(Response::Invitation {
                    invitation_text: secret_invitation(&invitation)?,
                })
            }
            Request::InvitePrecode { max_uses, ttl_secs } => {
                if *max_uses == 0 {
                    return Err(invalid("precode uses must be nonzero"));
                }
                let invitation = client
                    .issue_precode(expiry(*ttl_secs)?, Some(u64::from(*max_uses)))
                    .await
                    .map_err(failed("could not issue the precode"))?;
                Ok(Response::Invitation {
                    invitation_text: secret_invitation(&invitation)?,
                })
            }
            Request::InviteGuest {
                alias,
                services,
                ttl_secs,
            } => invite_guests(client, alias.as_deref(), services, *ttl_secs).await,
            Request::ListRequests => {
                let snapshot = client
                    .membership_view(ViewScope::PendingAdmissions)
                    .await
                    .map_err(|_| error(Code::Internal, "could not read pending requests"))?;
                Ok(Response::Requests {
                    requests: snapshot
                        .view
                        .pending_admissions
                        .into_iter()
                        .map(join_request_dto)
                        .collect(),
                })
            }
            Request::ApproveRequest {
                applicant,
                request_id,
            }
            | Request::RejectRequest {
                applicant,
                request_id,
            } => {
                let entry = AdmissionRequest::from_ids(applicant, request_id).map_err(invalid)?;
                let approve = matches!(request, Request::ApproveRequest { .. });
                client
                    .decide_admission(&entry, approve)
                    .await
                    .map_err(|err| match err.downcast_ref::<ManualAdmissionError>() {
                        Some(ManualAdmissionError::NotPending) => error(
                            Code::NotFound,
                            "no pending admission request for this applicant and request ID",
                        ),
                        Some(ManualAdmissionError::Rejected) => {
                            error(Code::PermissionDenied, "admission decision not permitted")
                        }
                        _ => failed("could not decide the admission request")(err),
                    })?;
                Ok(Response::Ok)
            }
            Request::AclGet => acl_get(client).await,
            Request::HostLocalAcl => Ok(Response::HostLocalAcl {
                snapshot: local_acl(client, true, false).await?,
            }),
            Request::ProviderRules => Ok(Response::ProviderRules {
                rules: client.serve_rule_summaries(),
            }),
            Request::AclSetService { service, enabled } => {
                let service = parse_service(service)?;
                let _update = match service {
                    Service::TcpForward | Service::UdpForward => None,
                    _ => Some(Exclusive::begin(&self.serve_update)?),
                };
                set_service(client, service, *enabled, &self.data_dir).await
            }
            Request::AclSetPeerRule {
                peer,
                service,
                allowed,
            } => {
                let peer = key(resolve(client, peer).await?)?;
                set_peer_rule(client, peer, parse_service(service)?, *allowed).await
            }
            Request::ServeList => Ok(Response::Serve {
                entries: client
                    .serve_rule_summaries()
                    .into_iter()
                    .map(LocalApiServeEntryDto::from)
                    .collect(),
            }),
            Request::ServeAdd {
                target,
                label,
                allowed_peers,
            } => {
                let (protocol, target) = parse_serve_target(target)?;
                let snapshot = remote_members(client).await?;
                let candidates = peer_candidates(&snapshot);
                let mut allowed = BTreeSet::new();
                for selector in allowed_peers {
                    let id =
                        crate::peer_selection::resolve_candidates(candidates.clone(), selector)?;
                    allowed.insert(key(id)?);
                }
                add_serve_rule(client, protocol, target, label.as_deref(), allowed).await?;
                Ok(Response::Ok)
            }
            Request::ServeRemove { target } => {
                let (protocol, target) = parse_serve_target(target)?;
                client
                    .update_serve_config(ServeEdit::RemoveTarget { protocol, target })
                    .await
                    .map_err(serve_failure("could not remove the serve target"))?;
                Ok(Response::Ok)
            }
            Request::ForwardList => Ok(Response::Forwards {
                entries: list_forwards(client)?,
            }),
            Request::ForwardAddBg { .. } => {
                let (response, mut rollback) = self.prepare_background_forward(request).await?;
                rollback.disarm();
                Ok(response)
            }
            Request::ForwardRemove { id } => {
                stop_host_forward(client, id).await?;
                Ok(Response::Ok)
            }
            Request::FilesList => Ok(Response::Files {
                tasks: client
                    .file_tasks()
                    .iter()
                    .map(|task| {
                        let mut dto = FileTaskStatusDto::from(task);
                        dto.local_path = None;
                        dto
                    })
                    .collect(),
            }),
            Request::FileApprove { task_id } => file_decision(client.approve_file(task_id)),
            Request::FileReject { task_id } => file_decision(client.reject_file(task_id)),
            Request::FileCancel { task_id } => file_decision(client.cancel_file(task_id)),
            Request::FileAbandon { task_id } => abandon_file(client, task_id),
            Request::FileResume { task_id } => {
                client
                    .continue_file(task_id)
                    .await
                    .map_err(failed("could not resume the file transfer"))?;
                Ok(Response::Ok)
            }
            Request::RecoveryCardExport { passphrase } => {
                secrets::export_card(client, Some(passphrase.clone())).await
            }
            Request::RecoveryCardExportPaper {
                confirm_plaintext_paper,
            } => {
                require_confirmation(
                    *confirm_plaintext_paper,
                    "confirm plaintext paper recovery card export",
                )?;
                secrets::export_card(client, None).await
            }
            Request::LeaveNetwork { confirm } => leave_network(client, *confirm).await,
            Request::ReapplyAfterRemoval => {
                client
                    .new_saved_manual_attempt()
                    .await
                    .map_err(failed("could not reapply with the saved invitation"))?;
                Ok(Response::Ok)
            }
            Request::AdminAction { action } => admin(client, action).await,
            Request::VirtualNetworkStatus
            | Request::SubnetRoutes
            | Request::SubnetConflicts { .. }
            | Request::VirtualNetworkAclBy { .. }
            | Request::SetVirtualIpRuleBy { .. }
            | Request::SetSubnetRuleBy { .. }
            | Request::WithdrawSubnetRouteBy { .. }
            | Request::ApproveSubnetRouteBy { .. }
            | Request::VirtualNetworkAcl { .. }
            | Request::SetVirtualNetworkEnabled { .. }
            | Request::ClaimVirtualIp { .. }
            | Request::AcceptSubnetRoute { .. }
            | Request::SetVirtualNetworkPool { .. }
            | Request::SetVirtualIpRule { .. }
            | Request::SetSubnetRule { .. }
            | Request::AdvertiseSubnetRoute { .. }
            | Request::WithdrawSubnetRoute { .. }
            | Request::ApproveSubnetRoute { .. }
            | Request::RevokeSubnetRoute { .. } => {
                local_virtual_network(client, tier, request).await
            }
            Request::NetworkPolicyGet => {
                let snapshot = client
                    .network_policy_snapshot()
                    .await
                    .map_err(failed("could not read network access policy"))?;
                Ok(Response::NetworkPolicy { snapshot })
            }
            Request::NetworkPolicySet { policy } => {
                let snapshot = client
                    .save_network_policy(policy.clone())
                    .await
                    .map_err(|err| {
                        let is_perm = err
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|io_err| {
                                io_err.kind() == std::io::ErrorKind::PermissionDenied
                            })
                            || {
                            let msg = err.to_string();
                            msg.contains("genesis")
                                || msg.contains("Genesis")
                                || msg.contains("创世")
                        };
                        if is_perm {
                            error(Code::PermissionDenied, err.to_string())
                        } else {
                            error(Code::InvalidArgument, err.to_string())
                        }
                    })?;
                Ok(Response::NetworkPolicy { snapshot })
            }
            Request::NetworkPolicyResetOfficial => {
                let snapshot = client
                    .reset_network_policy_official()
                    .await
                    .map_err(|err| {
                        let is_perm = err
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|io_err| {
                                io_err.kind() == std::io::ErrorKind::PermissionDenied
                            })
                            || {
                            let msg = err.to_string();
                            msg.contains("genesis")
                                || msg.contains("Genesis")
                                || msg.contains("创世")
                        };
                        if is_perm {
                            error(Code::PermissionDenied, err.to_string())
                        } else {
                            failed("could not reset network access policy")(err)
                        }
                    })?;
                Ok(Response::NetworkPolicy { snapshot })
            }
            Request::ProbeCustomNode { url, token } => {
                let result = client
                    .probe_custom_node(url, token.as_ref().map(|s| s.as_str()))
                    .await
                    .map_err(|err| error(Code::InvalidArgument, err.to_string()))?;
                Ok(Response::CustomNodeProbe { result })
            }
            Request::NetworkPrefsGet => Ok(Response::NetworkPrefs {
                prefs: client.local_network_prefs(),
            }),
            Request::NetworkPrefsSet { prefs } => {
                let updated = client
                    .save_local_network_prefs(*prefs)
                    .await
                    .map_err(failed("could not save local network preferences"))?;
                Ok(Response::NetworkPrefs { prefs: updated })
            }
            Request::ReprobeMemberDirect { peer } => {
                let peer_id = resolve(client, peer).await?;
                client
                    .reprobe_member_direct(endpoint(peer_id)?)
                    .await
                    .map_err(failed("could not re-probe direct path to peer"))?;
                Ok(Response::Ok)
            }
            Request::DailySubprefsGet => Ok(Response::DailySubprefs {
                subprefs: client.daily_service_subprefs().await,
            }),
            Request::DailySubprefsSet {
                clipboard_allow_images,
                notification_sound_enabled,
                desktop_input_sync_lock_screen,
            } => {
                let mut current = client.daily_service_subprefs().await;
                if let Some(allow) = *clipboard_allow_images {
                    current.clipboard_allow_images = allow;
                }
                if let Some(sound) = *notification_sound_enabled {
                    current.notification_sound_enabled = sound;
                }
                if let Some(sync_lock) = *desktop_input_sync_lock_screen {
                    current.desktop_input_sync_lock_screen = sync_lock;
                }
                let subprefs = client
                    .set_daily_service_subprefs(current)
                    .await
                    .map_err(failed("could not update daily service preferences"))?;
                Ok(Response::DailySubprefs { subprefs })
            }
            Request::CreateTerminalWorkspace { peer, workspace } => {
                let peer_id = resolve(client, peer).await?;
                let workspace = client
                    .create_terminal_workspace(
                        EndpointAddr::new(endpoint(peer_id)?),
                        workspace.clone(),
                    )
                    .await
                    .map_err(failed("could not create terminal workspace"))?;
                Ok(Response::TerminalWorkspaceCreated { workspace })
            }
            Request::TerminalEnvironments => {
                let environments = client
                    .terminal_environments_dto()
                    .await
                    .map_err(failed("could not probe terminal environments"))?;
                Ok(Response::TerminalEnvironments { environments })
            }
            Request::ConfigureTerminalProvider {
                directory,
                distribution,
                enabled,
            } => {
                let _update = Exclusive::begin(&self.serve_update)?;
                let config = client
                    .configure_terminal_provider(
                        directory.clone(),
                        distribution.clone(),
                        *enabled,
                    )
                    .await
                    .map_err(provider_config_failure(
                        "could not configure terminal provider",
                    ))?;
                Ok(Response::TerminalProviderConfigured { config })
            }
            Request::ConfigureWebOrigins {
                origins,
                trust_roots_pem,
            } => {
                let _update = Exclusive::begin(&self.serve_update)?;
                let (enabled, origins) = client
                    .configure_web_origins(origins.clone(), trust_roots_pem.clone())
                    .await
                    .map_err(provider_config_failure("could not configure web origins"))?;
                Ok(Response::WebOriginsConfigured { enabled, origins })
            }
            Request::OpenWebProxy { peer, url } => {
                let peer_id = resolve(client, peer).await?;
                let session = client
                    .open_web_proxy(EndpointAddr::new(endpoint(peer_id)?), url)
                    .await
                    .map_err(open_web_proxy_failure)?;
                Ok(Response::WebProxyOpened { session })
            }
            Request::CloseWebProxy { id } => {
                let closed = client.close_web_proxy(id).await;
                Ok(Response::WebProxyClosed { closed })
            }
            Request::Ping { .. }
            | Request::Status
            | Request::Netcheck
            | Request::ExportRedactedLog { .. }
            | Request::OpenStream { .. }
            | Request::StreamResize { .. }
            | Request::StreamClose { .. }
            | Request::RecordRecoveryCardDelivery { .. }
            | Request::AcknowledgeRecoverySaved
            | Request::Init { .. }
            | Request::Join { .. }
            | Request::Up
            | Request::Down
            | Request::PairStart { .. }
            | Request::PairCurrent
            | Request::PairCancel
            | Request::SetConfig(_)
            | Request::OpenArchive { .. } => {
                unreachable!("dispatched before requiring a running node")
            }
        }
    }

    pub(super) async fn prepare_background_forward(
        &self,
        request: &Request,
    ) -> ApiResult<(Response, streams::NativeStream)> {
        let Request::ForwardAddBg {
            peer,
            bind_addr,
            target,
            protocol,
        } = request
        else {
            unreachable!("only a background forward needs a response rollback guard");
        };
        let active = self.active().await?;
        let peer = resolve(&active.client, peer).await?;
        let (entry, rollback) =
            prepare_host_forward(active.client, peer, bind_addr, target, protocol).await?;
        Ok((Response::ForwardAdded { entry }, rollback))
    }

    #[cfg(target_os = "linux")]
    pub(super) async fn unix_ordinary_invitation(&self, tier: LocalApiAccessTier) -> ApiResult {
        if !access_tier_allows(tier, Operator) {
            return Err(error(
                Code::PermissionDenied,
                "invitation requires operator access",
            ));
        }
        let active = self.active().await?;
        let _transition = active.client.migration.transition.lock().await;
        let invitation = active.client.invitation().await.map_err(|err| {
            if matches!(
                err.downcast_ref::<ManualAdmissionError>(),
                Some(ManualAdmissionError::Rejected)
            ) {
                error(
                    Code::PermissionDenied,
                    "network administrator access is required",
                )
            } else {
                failed("could not read the ordinary invitation")(err)
            }
        })?;
        if active.cancel.is_cancelled() {
            return Err(error(
                Code::Conflict,
                "the node changed during the invitation request",
            ));
        }
        Ok(Response::Invitation {
            invitation_text: secret_invitation(&invitation)?,
        })
    }

    async fn netcheck(&self, redact_addresses: bool) -> LocalApiNetcheckDto {
        let active = self.active().await.ok();
        crate::netcheck::build_host_netcheck(
            active.as_ref().map(|active| active.client.as_ref()),
            redact_addresses,
        )
        .await
    }

    async fn diagnostic_log(&self, max_bytes: Option<usize>) -> Response {
        let limit = max_bytes
            .unwrap_or(DEFAULT_DIAGNOSTIC_LOG_BYTES)
            .min(MAX_DIAGNOSTIC_LOG_BYTES);
        if limit == 0 {
            return Response::RedactedLog {
                text: String::new(),
            };
        }
        let audit_lines: Vec<String> = {
            let log = self
                .log
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            log.iter().cloned().collect()
        };
        let data_dir = self.data_dir.clone();
        let override_log_dir = std::env::var_os("MIOCUBE_LOG_DIR")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        let override_link_log_path = std::env::var_os("MIOCUBE_LINK_LOG_PATH")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        let text = tokio::task::spawn_blocking(move || {
            collect_unified_diagnostic_log(
                &audit_lines,
                &data_dir,
                limit,
                override_log_dir.as_deref(),
                override_link_log_path.as_deref(),
            )
        })
        .await
        .unwrap_or_default();
        Response::RedactedLog { text }
    }
}

const DEFAULT_DIAGNOSTIC_LOG_BYTES: usize = 32 * 1024;
const MAX_DIAGNOSTIC_LOG_BYTES: usize = 256 * 1024;
const MAX_TAIL_READ_BYTES: usize = 512 * 1024;

fn tail_audit_lines(audit_lines: &[String], limit: usize) -> String {
    if limit == 0 || audit_lines.is_empty() {
        return String::new();
    }
    let mut used = 0usize;
    let lines: Vec<_> = audit_lines
        .iter()
        .rev()
        .take_while(|line| {
            used += line.len();
            used <= limit
        })
        .collect();
    lines.into_iter().rev().map(String::as_str).collect()
}

fn find_latest_log_file(dirs: &[PathBuf], prefix: &str) -> Option<(PathBuf, String, u64)> {
    let mut best: Option<(std::time::SystemTime, String, PathBuf, u64)> = None;
    for dir in dirs {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.file_type().is_file() {
                continue;
            }
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            if !name.starts_with(prefix) || !name.ends_with(".log") {
                continue;
            }
            let modified = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            let candidate = (modified, name.to_owned(), path, meta.len());
            let is_newer = best.as_ref().is_none_or(|current| {
                candidate.0 > current.0 || (candidate.0 == current.0 && candidate.1 > current.1)
            });
            if is_newer {
                best = Some(candidate);
            }
        }
    }
    best.map(|(_, name, path, len)| (path, name, len))
}

fn read_redacted_log_tail(path: &Path, limit: usize) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};

    if limit == 0 {
        return Some(String::new());
    }
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let mut file = fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let read_window = limit.saturating_mul(2).min(MAX_TAIL_READ_BYTES) as u64;
    let start = len.saturating_sub(read_window);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut raw = Zeroizing::new(Vec::new());
    file.take(len - start).read_to_end(&mut raw).ok()?;
    Some(sanitize_diagnostic_log_bytes(&raw, limit, start > 0))
}

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    let cgnat = a == 100 && (64..=127).contains(&b);
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || cgnat)
}

fn is_public_ipv6(ip: std::net::Ipv6Addr) -> bool {
    let seg0 = ip.segments()[0];
    let unique_local = (seg0 & 0xfe00) == 0xfc00;
    let link_local = (seg0 & 0xffc0) == 0xfe80;
    !(ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() || unique_local || link_local)
}

fn parse_port_digits(bytes: &[u8], start: usize) -> Option<(u16, usize)> {
    let mut end = start;
    while end < bytes.len() && bytes[end].is_ascii_digit() && end - start < 6 {
        end += 1;
    }
    if end == start || end - start > 5 {
        return None;
    }
    if end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'.') {
        return None;
    }
    let port_str = std::str::from_utf8(&bytes[start..end]).ok()?;
    let port = port_str.parse::<u16>().ok()?;
    Some((port, end))
}

fn try_redact_ipv4_token(line: &str, start: usize) -> Option<(String, usize)> {
    let bytes = line.as_bytes();
    if start > 0
        && (bytes[start - 1].is_ascii_alphanumeric()
            || matches!(bytes[start - 1], b'.' | b':' | b'/'))
    {
        return None;
    }
    let mut pos = start;
    let mut dots = 0usize;
    while pos < bytes.len() && pos - start <= 15 {
        if bytes[pos].is_ascii_digit() {
            pos += 1;
        } else if bytes[pos] == b'.' && dots < 3 {
            dots += 1;
            pos += 1;
        } else {
            break;
        }
    }
    if dots != 3 {
        return None;
    }
    if pos < bytes.len() && bytes[pos] == b':' {
        let ip: Ipv4Addr = line[start..pos].parse().ok()?;
        let (_port, end) = parse_port_digits(bytes, pos + 1)?;
        if !is_public_ipv4(ip) {
            return None;
        }
        let [a, b, _, _] = ip.octets();
        return Some((format!("{a}.{b}.x.x:0"), end));
    }
    // Bare public IPv4 without `:port` (exclude CIDR `/len`, dotted versions `1.2.3.4.5`, or identifiers).
    if pos < bytes.len()
        && (bytes[pos].is_ascii_alphanumeric() || matches!(bytes[pos], b'.' | b'/' | b'_'))
    {
        return None;
    }
    let ip: Ipv4Addr = line[start..pos].parse().ok()?;
    if !is_public_ipv4(ip) {
        return None;
    }
    let [a, b, _, _] = ip.octets();
    Some((format!("{a}.{b}.x.x"), pos))
}

fn try_redact_bare_ipv6(line: &str, start: usize) -> Option<(String, usize)> {
    let bytes = line.as_bytes();
    if start > 0
        && (bytes[start - 1].is_ascii_alphanumeric()
            || matches!(bytes[start - 1], b':' | b'[' | b'.' | b'/'))
    {
        return None;
    }
    let mut end = start;
    let mut colons = 0usize;
    while end < bytes.len() && end - start <= 45 {
        let b = bytes[end];
        if b.is_ascii_hexdigit() {
            end += 1;
        } else if b == b':' {
            colons += 1;
            end += 1;
        } else {
            break;
        }
    }
    if colons < 2 {
        return None;
    }
    if end < bytes.len()
        && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'/' | b']' | b'_'))
    {
        return None;
    }
    let ip: std::net::Ipv6Addr = line[start..end].parse().ok()?;
    if !is_public_ipv6(ip) {
        return None;
    }
    let segs = ip.segments();
    Some((format!("{:x}:{:x}:{:x}::", segs[0], segs[1], segs[2]), end))
}

fn try_redact_ipv6_socket(line: &str, start: usize) -> Option<(String, usize)> {
    let bytes = line.as_bytes();
    if bytes.get(start) != Some(&b'[') {
        return None;
    }
    let search_end = (start + 48).min(bytes.len());
    let close_rel = bytes[start + 1..search_end]
        .iter()
        .position(|&byte| byte == b']')?;
    let close = start + 1 + close_rel;
    let ip: std::net::Ipv6Addr = line[start + 1..close].parse().ok()?;
    if !is_public_ipv6(ip) {
        return None;
    }
    let segs = ip.segments();
    if bytes.get(close + 1) == Some(&b':')
        && let Some((_port, end)) = parse_port_digits(bytes, close + 2)
    {
        return Some((format!("[{:x}:{:x}:{:x}::]:0", segs[0], segs[1], segs[2]), end));
    }
    Some((format!("[{:x}:{:x}:{:x}::]", segs[0], segs[1], segs[2]), close + 1))
}

fn try_redact_opaque_secret_blob(line: &str, start: usize) -> Option<(&'static str, usize)> {
    let bytes = line.as_bytes();
    if start > 0 && bytes[start - 1].is_ascii_alphanumeric() {
        return None;
    }
    let mut end = start;
    let mut has_non_hex_base64 = false;
    let mut has_upper = false;
    let mut has_lower = false;
    let mut has_digit = false;
    while end < bytes.len()
        && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'-' | b'_' | b'+' | b'='))
    {
        let b = bytes[end];
        if !b.is_ascii_hexdigit() {
            has_non_hex_base64 = true;
        }
        has_upper |= b.is_ascii_uppercase();
        has_lower |= b.is_ascii_lowercase();
        has_digit |= b.is_ascii_digit();
        end += 1;
    }
    let len = end - start;
    // Preserve 64-char lowercase hex public EndpointIds while scrubbing high-entropy
    // mixed-case/base64url secret blobs (>= 40 chars) or > 64-char hex keys.
    let is_public_endpoint_id = len == 64 && !has_non_hex_base64 && !has_upper;
    if is_public_endpoint_id {
        return None;
    }
    if (len >= 40 && has_non_hex_base64 && has_upper && has_lower && has_digit) || len > 64 && !has_non_hex_base64 {
        return Some(("[redacted-secret]", end));
    }
    None
}

fn redact_public_socket_addrs(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'['
            && let Some((replacement, end)) = try_redact_ipv6_socket(line, i)
        {
            out.push_str(&replacement);
            i = end;
            continue;
        }
        if bytes[i].is_ascii_digit()
            && let Some((replacement, end)) = try_redact_ipv4_token(line, i)
        {
            out.push_str(&replacement);
            i = end;
            continue;
        }
        if (bytes[i].is_ascii_hexdigit() || bytes[i] == b':')
            && let Some((replacement, end)) = try_redact_bare_ipv6(line, i)
        {
            out.push_str(&replacement);
            i = end;
            continue;
        }
        if bytes[i].is_ascii_alphanumeric()
            && let Some((replacement, end)) = try_redact_opaque_secret_blob(line, i)
        {
            out.push_str(replacement);
            i = end;
            continue;
        }
        let ch = line[i..].chars().next().expect("valid utf-8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn sanitize_diagnostic_log_bytes(
    bytes: &[u8],
    limit: usize,
    drop_first_partial_line: bool,
) -> String {
    const SENSITIVE_MARKERS: &[&str] = &[
        "password",
        "passwd",
        "passphrase",
        "pwd=",
        "token",
        "auth_token",
        "bearer",
        "authorization",
        "secret",
        "admission_secret",
        "network_secret",
        "credential",
        "recovery card",
        "recovery_card",
        "recovery-card",
        "recoverycard",
        "miocube-recovery",
        "api_key",
        "private_key",
        "secret_key",
        "signing_key",
        "genesis_key",
        "-----begin",
        "miocube://",
        "miocube-onboarding://",
        "miocube-invite",
        "miocube-guest",
        "precode",
        "invitation",
        "invite_code",
        "invite=",
    ];

    if limit == 0 {
        return String::new();
    }
    let slice = if drop_first_partial_line {
        match bytes.iter().position(|&byte| byte == b'\n') {
            Some(newline) => &bytes[newline + 1..],
            None => return String::new(),
        }
    } else {
        bytes
    };

    let mut sanitized_lines = Vec::new();
    for raw in slice.split_inclusive(|&byte| byte == b'\n') {
        let trailing_newline = raw.ends_with(b"\n");
        let redacted_line = match std::str::from_utf8(raw) {
            Ok(line) => {
                let lower = Zeroizing::new(line.to_ascii_lowercase());
                let has_sensitive_marker =
                    SENSITIVE_MARKERS.iter().any(|marker| lower.contains(*marker));
                let has_url_credentials = line.split("://").skip(1).any(|rest| {
                    rest.split(|c: char| "/?#\"'<>".contains(c) || c.is_whitespace())
                        .next()
                        .is_some_and(|authority| authority.contains('@'))
                });
                if has_sensitive_marker || has_url_credentials {
                    if trailing_newline {
                        "[redacted]\n".to_owned()
                    } else {
                        "[redacted]".to_owned()
                    }
                } else {
                    redact_public_socket_addrs(line)
                }
            }
            Err(_) => {
                if trailing_newline {
                    "[redacted]\n".to_owned()
                } else {
                    "[redacted]".to_owned()
                }
            }
        };
        sanitized_lines.push(redacted_line);
    }

    let mut used = 0usize;
    let kept: Vec<_> = sanitized_lines
        .into_iter()
        .rev()
        .take_while(|line| {
            used += line.len();
            used <= limit
        })
        .collect();
    kept.into_iter().rev().collect()
}

fn format_log_section(header: &str, body: String, budget: usize) -> String {
    if body.is_empty() || budget == 0 {
        return String::new();
    }
    if header.len() + body.len() <= budget {
        let mut out = String::with_capacity(header.len() + body.len());
        out.push_str(header);
        out.push_str(&body);
        out
    } else if body.len() <= budget {
        body
    } else {
        String::new()
    }
}

fn collect_unified_diagnostic_log(
    audit_lines: &[String],
    data_dir: &Path,
    limit: usize,
    override_log_dir: Option<&Path>,
    override_link_log_path: Option<&Path>,
) -> String {
    if limit == 0 {
        return String::new();
    }
    let mut candidate_dirs = vec![data_dir.join("logs")];
    if let Some(dir) = override_log_dir
        && !candidate_dirs.iter().any(|existing| existing == dir)
    {
        candidate_dirs.push(dir.to_path_buf());
    }

    let runtime_file = find_latest_log_file(&candidate_dirs, "service-runtime-");
    let link_file = override_link_log_path
        .and_then(|path| {
            let meta = fs::symlink_metadata(path).ok()?;
            if !meta.file_type().is_file() {
                return None;
            }
            let name = path.file_name()?.to_str()?.to_owned();
            Some((path.to_path_buf(), name, meta.len()))
        })
        .or_else(|| find_latest_log_file(&candidate_dirs, "link-"));

    if runtime_file.is_none() && link_file.is_none() {
        return tail_audit_lines(audit_lines, limit);
    }

    let mut sections = Vec::new();
    let mut remaining = limit;

    if !audit_lines.is_empty() {
        let audit_budget = (limit / 4).max(limit.min(512)).min(remaining);
        let header = "=== local-api ===\n";
        let body_budget = audit_budget.saturating_sub(header.len());
        let body = if body_budget > 0 {
            tail_audit_lines(audit_lines, body_budget)
        } else {
            tail_audit_lines(audit_lines, audit_budget)
        };
        let section = format_log_section(header, body, audit_budget);
        if !section.is_empty() {
            remaining = remaining.saturating_sub(section.len());
            sections.push(section);
        }
    }

    match (runtime_file, link_file) {
        (Some((runtime_path, runtime_name, _)), Some((link_path, link_name, link_len))) => {
            let runtime_header = format!("=== service-runtime ({runtime_name}) ===\n");
            let link_header = format!("=== link ({link_name}) ===\n");
            let link_len_usize = usize::try_from(link_len).unwrap_or(usize::MAX);
            let link_target = (remaining * 3 / 5).min(
                link_len_usize.saturating_add(link_header.len()),
            );
            let runtime_budget = remaining.saturating_sub(link_target).max(remaining * 2 / 5);
            let runtime_body_budget = runtime_budget.saturating_sub(runtime_header.len());
            if let Some(body) = read_redacted_log_tail(&runtime_path, runtime_body_budget) {
                let section = format_log_section(&runtime_header, body, runtime_budget);
                if !section.is_empty() {
                    remaining = remaining.saturating_sub(section.len());
                    sections.push(section);
                }
            }
            let link_body_budget = remaining.saturating_sub(link_header.len());
            if let Some(body) = read_redacted_log_tail(&link_path, link_body_budget) {
                let section = format_log_section(&link_header, body, remaining);
                if !section.is_empty() {
                    sections.push(section);
                }
            }
        }
        (Some((runtime_path, runtime_name, _)), None) => {
            let header = format!("=== service-runtime ({runtime_name}) ===\n");
            let body_budget = remaining.saturating_sub(header.len());
            if let Some(body) = read_redacted_log_tail(&runtime_path, body_budget) {
                let section = format_log_section(&header, body, remaining);
                if !section.is_empty() {
                    sections.push(section);
                }
            }
        }
        (None, Some((link_path, link_name, _))) => {
            let header = format!("=== link ({link_name}) ===\n");
            let body_budget = remaining.saturating_sub(header.len());
            if let Some(body) = read_redacted_log_tail(&link_path, body_budget) {
                let section = format_log_section(&header, body, remaining);
                if !section.is_empty() {
                    sections.push(section);
                }
            }
        }
        (None, None) => {}
    }

    sections.concat()
}

pub(super) fn alias(alias: &Option<String>) -> ApiResult<Option<DeviceAlias>> {
    alias
        .as_deref()
        .map(DeviceAlias::new)
        .transpose()
        .map_err(|_| invalid("invalid device alias"))
}

fn expiry(ttl_secs: u64) -> ApiResult<u64> {
    service_policy::now()
        .checked_add(ttl_secs)
        .filter(|_| ttl_secs > 0)
        .ok_or_else(|| invalid("invalid invitation lifetime"))
}

fn secret_invitation(
    invitation: &crate::client_invitation::ClientInvitation,
) -> ApiResult<LocalApiSecret> {
    invitation
        .text()
        .map(Into::into)
        .map_err(|_| error(Code::Internal, "could not encode the invitation"))
}

pub(super) fn key(id: NodeId) -> ApiResult<VerifyingKey> {
    VerifyingKey::from_bytes(id.as_bytes()).map_err(|_| invalid("invalid peer key"))
}

pub(super) fn endpoint(id: NodeId) -> ApiResult<EndpointId> {
    EndpointId::from_bytes(id.as_bytes()).map_err(|_| invalid("invalid peer endpoint"))
}

pub(super) async fn online_members(client: &NativeClient) -> BTreeSet<NodeId> {
    client
        .member_links()
        .await
        .peers
        .iter()
        .filter(|link| link.session.is_some())
        .map(|link| NodeId::from_bytes(*link.peer.as_bytes()))
        .collect()
}

async fn peers(client: &NativeClient) -> ApiResult<Vec<LocalApiPeerDto>> {
    let snapshot = remote_members(client).await?;
    let online = online_members(client).await;
    let runtime = client.runtime();
    let access = {
        let node = runtime.node.lock().await;
        let services = runtime.services.lock().await;
        services.access_shared(&node).ok()
    };
    Ok(snapshot
        .view
        .members
        .into_iter()
        .filter(|member| !member.current)
        .map(|member| {
            let node_id = NodeId::from_bytes(*member.id.as_bytes());
            LocalApiPeerDto {
                node_id,
                role: member_role(&member),
                alias: member.display_name,
                online: online.contains(&node_id),
                active_services: ACL_SERVICES
                    .into_iter()
                    .filter_map(|(wire, service)| {
                        let d = access.as_ref()?.current_declaration(member.id, service)?;
                        (d.capable && d.enabled).then(|| wire.as_str().to_owned())
                    })
                    .collect(),
            }
        })
        .collect())
}

async fn remote_members(
    client: &NativeClient,
) -> ApiResult<crate::native_client::NativeMembershipSnapshot> {
    client
        .membership_view(ViewScope::Members)
        .await
        .map_err(failed("could not read members"))
}

fn peer_candidates(
    snapshot: &crate::native_client::NativeMembershipSnapshot,
) -> impl Iterator<Item = (NodeId, Option<&str>)> + Clone {
    snapshot
        .view
        .members
        .iter()
        .filter(|member| !member.current)
        .map(|member| {
            (
                NodeId::from_bytes(*member.id.as_bytes()),
                member.display_name.as_deref(),
            )
        })
}

pub(super) async fn resolve(client: &NativeClient, selector: &str) -> ApiResult<NodeId> {
    let snapshot = remote_members(client).await?;
    crate::peer_selection::resolve_candidates(peer_candidates(&snapshot), selector)
}

#[cfg(test)]
pub(super) use crate::peer_selection::resolve_peer;

fn parse_service(name: &str) -> ApiResult<Service> {
    ACL_SERVICES
        .into_iter()
        .find_map(|(wire, service)| (name == wire.as_str()).then_some(service))
        .ok_or_else(|| invalid("unknown service"))
}

pub(super) async fn active_services(client: &NativeClient) -> Vec<String> {
    use crate::native_services::ActiveLocalService;

    client
        .active_local_services()
        .await
        .into_iter()
        .map(|service| match service {
            ActiveLocalService::Provider(service) => acl_service(service).as_str().to_owned(),
            ActiveLocalService::VirtualNetwork => "virtual_network".to_owned(),
        })
        .collect()
}

async fn local_virtual_network(
    client: &NativeClient,
    tier: LocalApiAccessTier,
    request: &Request,
) -> ApiResult {
    use UserControlRequest as User;

    let runtime = client.runtime();
    let network = &runtime.virtual_network;
    let resolve = |selector: &LocalApiPeerSelector| {
        client
            .resolve_virtual_network_peer(selector)
            .map_err(|code| {
                error(
                    code,
                    "select a unique virtual network peer by signing-key ID",
                )
            })
    };
    let offer_id = |offer: &LocalApiOfferSelector, provider: &Option<LocalApiPeerSelector>| {
        let provider = provider.as_ref().map(resolve).transpose()?;
        client
            .resolve_virtual_network_offer(offer, provider)
            .map_err(|code| {
                error(
                    code,
                    "select a unique route offer using offer:<digest> or --provider <PEER>",
                )
            })
    };
    let request = match request {
        Request::VirtualNetworkStatus => User::VirtualNetworkStatus,
        Request::SubnetRoutes => {
            network
                .reject_guest()
                .map_err(|err| virtual_network_failure(err.into()))?;
            return Ok(Response::SubnetRoutes {
                routes: client
                    .list_virtual_network_routes()
                    .await
                    .map_err(virtual_network_failure)?,
            });
        }
        Request::SubnetConflicts { query } => User::SubnetConflicts {
            query: query.clone(),
        },
        Request::VirtualNetworkAclBy { provider } => User::VirtualNetworkAcl {
            provider: Some(resolve(provider)?),
        },
        Request::SetVirtualIpRuleBy {
            provider,
            peer,
            selector,
            effect,
        } => User::SetVirtualIpRule {
            provider: provider.as_ref().map(resolve).transpose()?,
            peer: resolve(peer)?,
            selector: selector.clone(),
            effect: *effect,
        },
        Request::SetSubnetRuleBy {
            provider,
            route_id,
            peer,
            sub_prefix,
            selector,
            effect,
        } => User::SetSubnetRule {
            provider: provider.as_ref().map(resolve).transpose()?,
            route_id: route_id.clone(),
            peer: resolve(peer)?,
            sub_prefix: sub_prefix.clone(),
            selector: selector.clone(),
            effect: *effect,
        },
        Request::WithdrawSubnetRouteBy { offer, provider } => User::WithdrawSubnetRoute {
            offer_id: offer_id(offer, provider)?,
        },
        Request::ApproveSubnetRouteBy {
            offer,
            provider,
            approve_as_backup_for,
            priority,
        } => User::ApproveSubnetRoute {
            offer_id: offer_id(offer, provider)?,
            approve_as_backup_for: approve_as_backup_for.clone(),
            priority: *priority,
        },
        Request::VirtualNetworkAcl { provider } => User::VirtualNetworkAcl {
            provider: *provider,
        },
        Request::SetVirtualNetworkEnabled { enabled } => {
            User::SetVirtualNetworkEnabled { enabled: *enabled }
        }
        Request::ClaimVirtualIp {
            ipv4_salt,
            ipv6_salt,
        } => {
            client
                .runtime()
                .virtual_network
                .reject_guest()
                .map_err(|err| virtual_network_failure(err.into()))?;
            let status = client
                .claim_virtual_network_ip_salt(*ipv4_salt, *ipv6_salt)
                .await
                .map_err(virtual_network_failure)?;
            return Ok(Response::VirtualNetworkStatus {
                status: virtual_network_status_for_caller(status, tier),
            });
        }
        Request::AcceptSubnetRoute {
            route_id,
            enabled,
            via6,
        } => User::AcceptSubnetRoute {
            route_id: route_id.clone(),
            enabled: *enabled,
            via6: *via6,
            preferred_provider: None,
        },
        Request::SetVirtualNetworkPool {
            ipv4_cidr,
            ula_prefix,
        } => User::SetVirtualNetworkPool {
            ipv4_cidr: ipv4_cidr.clone(),
            ula_prefix: ula_prefix.clone(),
        },
        Request::SetVirtualIpRule {
            provider,
            peer,
            selector,
            effect,
        } => User::SetVirtualIpRule {
            provider: *provider,
            peer: *peer,
            selector: selector.clone(),
            effect: *effect,
        },
        Request::SetSubnetRule {
            provider,
            route_id,
            peer,
            sub_prefix,
            selector,
            effect,
        } => User::SetSubnetRule {
            provider: *provider,
            route_id: route_id.clone(),
            peer: *peer,
            sub_prefix: sub_prefix.clone(),
            selector: selector.clone(),
            effect: *effect,
        },
        Request::AdvertiseSubnetRoute {
            prefix,
            route_id,
            backup_for_route_id,
            label,
        } => User::AdvertiseSubnetRoute {
            prefix: prefix.clone(),
            route_id: route_id.clone(),
            backup_for_route_id: backup_for_route_id.clone(),
            label: label.clone(),
        },
        Request::WithdrawSubnetRoute { offer_id } => User::WithdrawSubnetRoute {
            offer_id: *offer_id,
        },
        Request::ApproveSubnetRoute {
            offer_id,
            approve_as_backup_for,
            priority,
        } => User::ApproveSubnetRoute {
            offer_id: *offer_id,
            approve_as_backup_for: approve_as_backup_for.clone(),
            priority: *priority,
        },
        Request::RevokeSubnetRoute { offer_id } => User::RevokeSubnetRoute {
            offer_id: *offer_id,
        },
        _ => unreachable!("only virtual-network requests reach this adapter"),
    };
    Ok(match call_virtual_network(client, tier, request).await? {
        UserControlResponse::Ok => Response::Ok,
        UserControlResponse::SubnetConflicts { page } => Response::SubnetConflicts { page },
        UserControlResponse::VirtualNetworkStatus { status } => {
            Response::VirtualNetworkStatus { status }
        }
        UserControlResponse::VirtualNetworkAcl { snapshot } => {
            Response::VirtualNetworkAcl { snapshot }
        }
        UserControlResponse::SubnetRouteAcceptance { route } => {
            Response::SubnetRouteAcceptance { route }
        }
        UserControlResponse::SubnetOfferCreated { offer_id } => {
            Response::SubnetOfferCreated { offer_id }
        }
        UserControlResponse::SubnetRouteApproved { route_id, site_id } => {
            Response::SubnetRouteApproved { route_id, site_id }
        }
        _ => unreachable!("virtual networking returns only virtual-network responses or Ok"),
    })
}

/// Shared dispatch after the transport has checked the request's minimum tier.
pub(crate) async fn call_virtual_network(
    client: &NativeClient,
    tier: LocalApiAccessTier,
    request: UserControlRequest,
) -> ApiResult<UserControlResponse> {
    use UserControlRequest as User;
    use UserControlResponse as Reply;

    let runtime = client.runtime();
    let local =
        VerifyingKeyId::from_bytes(*runtime.virtual_network.local_verifying_key().as_bytes());
    // An explicit selection of this device and the implicit provider are
    // identical for both the read and the two write operations.
    let provider_key = |provider: Option<VerifyingKeyId>| {
        provider
            .filter(|id| *id != local)
            .map(virtual_network_key)
            .transpose()
    };
    authorize_virtual_network_target(tier, &request, local, |id| {
        runtime
            .virtual_network
            .is_local_offer_owner(crate::virtual_network::SubnetOfferTarget::Id(id))
            .map_err(virtual_network_failure)
    })?;
    if !matches!(request, User::VirtualNetworkStatus) {
        runtime
            .virtual_network
            .reject_guest()
            .map_err(|err| virtual_network_failure(err.into()))?;
    }
    match request {
        User::VirtualNetworkStatus => Ok(Reply::VirtualNetworkStatus {
            status: virtual_network_status_for_caller(client.virtual_network_status().await, tier),
        }),
        User::SubnetConflicts { query } => {
            let page = client.subnet_conflicts(&query).map_err(|code| {
                error(code, "could not read route conflicts; refresh route status")
            })?;
            Ok(Reply::SubnetConflicts { page })
        }
        User::VirtualNetworkAcl { provider } => {
            let provider = provider_key(provider)?;
            let snapshot = client
                .get_virtual_network_acl(provider)
                .await
                .map_err(virtual_network_failure)?;
            Ok(Reply::VirtualNetworkAcl { snapshot })
        }
        User::SetVirtualNetworkEnabled { enabled } => {
            let status = client
                .set_virtual_network_enabled(enabled)
                .await
                .map_err(virtual_network_failure)?;
            Ok(Reply::VirtualNetworkStatus {
                status: virtual_network_status_for_caller(status, tier),
            })
        }
        User::ClaimVirtualIp { ipv4, ipv6 } => {
            let ipv4 = ipv4
                .as_deref()
                .map(|raw| raw.trim().parse::<std::net::Ipv4Addr>())
                .transpose()
                .map_err(|_| invalid("invalid virtual IP address"))?;
            let ipv6 = ipv6
                .as_deref()
                .map(|raw| raw.trim().parse::<std::net::Ipv6Addr>())
                .transpose()
                .map_err(|_| invalid("invalid virtual IP address"))?;
            let status = client
                .claim_virtual_network_conflict_ip(ipv4, ipv6)
                .await
                .map_err(virtual_network_failure)?;
            Ok(Reply::VirtualNetworkStatus {
                status: virtual_network_status_for_caller(status, tier),
            })
        }
        User::AcceptSubnetRoute {
            route_id,
            enabled,
            via6,
            preferred_provider,
        } => {
            let route = if enabled {
                let mode = if via6 {
                    SubnetAcceptMode::Via6
                } else {
                    SubnetAcceptMode::BareIpv4
                };
                let preferred_provider = preferred_provider.map(key).transpose()?;
                client
                    .accept_virtual_network_route(route_id, mode, preferred_provider)
                    .await
                    .map_err(virtual_network_failure)?
            } else {
                client
                    .unaccept_virtual_network_route_view(route_id)
                    .await
                    .map_err(virtual_network_failure)?
            };
            Ok(Reply::SubnetRouteAcceptance { route })
        }
        User::SetVirtualNetworkPool {
            ipv4_cidr,
            ula_prefix,
        } => {
            let status = client
                .set_virtual_network_pool(ipv4_cidr, ula_prefix)
                .await
                .map_err(virtual_network_failure)?;
            Ok(Reply::VirtualNetworkStatus {
                status: virtual_network_status_for_caller(status, tier),
            })
        }
        User::SetVirtualIpRule {
            provider,
            peer,
            selector,
            effect,
        } => {
            let provider = provider_key(provider)?;
            let snapshot = client
                .update_virtual_ip_rule(provider, virtual_network_key(peer)?, selector, effect)
                .await
                .map_err(virtual_network_failure)?;
            Ok(Reply::VirtualNetworkAcl { snapshot })
        }
        User::SetSubnetRule {
            provider,
            route_id,
            peer,
            sub_prefix,
            selector,
            effect,
        } => {
            let provider = provider_key(provider)?;
            let snapshot = client
                .update_subnet_rule(
                    provider,
                    route_id,
                    virtual_network_key(peer)?,
                    sub_prefix,
                    selector,
                    effect,
                )
                .await
                .map_err(virtual_network_failure)?;
            Ok(Reply::VirtualNetworkAcl { snapshot })
        }
        User::AdvertiseSubnetRoute {
            prefix,
            route_id,
            backup_for_route_id,
            label,
        } => {
            let offer_id = client
                .advertise_virtual_network_offer(prefix, label, route_id, backup_for_route_id)
                .await
                .map_err(virtual_network_failure)?;
            Ok(Reply::SubnetOfferCreated { offer_id })
        }
        User::WithdrawSubnetRoute { offer_id } => {
            client
                .withdraw_virtual_network_offer(*offer_id.as_bytes())
                .await
                .map_err(virtual_network_failure)?;
            Ok(Reply::Ok)
        }
        User::ApproveSubnetRoute {
            offer_id,
            approve_as_backup_for,
            priority,
        } => {
            let (route_id, site_id) = client
                .approve_virtual_network_offer(
                    *offer_id.as_bytes(),
                    approve_as_backup_for,
                    priority,
                )
                .await
                .map_err(virtual_network_failure)?;
            Ok(Reply::SubnetRouteApproved { route_id, site_id })
        }
        User::RevokeSubnetRoute { offer_id } => {
            client
                .revoke_virtual_network_offer(*offer_id.as_bytes())
                .await
                .map_err(virtual_network_failure)?;
            Ok(Reply::Ok)
        }
        _ => unreachable!("only authorized virtual-network requests reach this dispatcher"),
    }
}

fn virtual_network_status_for_caller(
    mut status: VirtualNetworkStatusDto,
    tier: LocalApiAccessTier,
) -> VirtualNetworkStatusDto {
    // The host-side flags already account for membership, network management
    // rights and, for pool changes, genesis custody.
    status.can_manage_local &= tier != ReadOnly;
    status.can_manage_pool &= tier == Admin;
    status.can_approve_routes &= tier == Admin;
    status.can_edit_remote_acl &= tier == Admin;
    status.can_edit_pool &= tier == Admin;
    status.can_manage_routes &= tier != ReadOnly;
    status
}

fn virtual_network_key(id: VerifyingKeyId) -> ApiResult<VerifyingKey> {
    // The IPC codec already requires a full key ID. Aliases are resolved by
    // callers before constructing a request; None is the local-provider form.
    key(NodeId::from_bytes(*id.as_bytes()))
}

/// The transport has already enforced the command tier. Both IPC protocols
/// use this second gate for operations whose privilege depends on the target.
pub(super) fn authorize_virtual_network_target(
    tier: LocalApiAccessTier,
    request: &UserControlRequest,
    local: VerifyingKeyId,
    is_local_offer: impl FnOnce(DigestId) -> ApiResult<bool>,
) -> ApiResult<()> {
    if tier == Admin {
        return Ok(());
    }
    match request {
        UserControlRequest::WithdrawSubnetRoute { offer_id } if !is_local_offer(*offer_id)? => {
            Err(error(
                Code::PermissionDenied,
                "withdrawing a remote subnet offer requires local administrator access",
            ))
        }
        UserControlRequest::SetVirtualIpRule {
            provider: Some(provider),
            ..
        }
        | UserControlRequest::SetSubnetRule {
            provider: Some(provider),
            ..
        } if *provider != local => Err(error(
            Code::PermissionDenied,
            "editing a remote virtual-network provider requires local administrator access",
        )),
        _ => Ok(()),
    }
}

fn virtual_network_failure(err: ClientError) -> Failure {
    use VirtualNetworkError::*;

    if let Some(reason) = err.downcast_ref::<VirtualNetworkError>() {
        let code = match reason {
            Guest
            | MembershipRequired
            | GenesisCustodyRequired
            | NetworkManageRequired
            | NotOfferProvider => Code::PermissionDenied,
            NotFound(_) => Code::NotFound,
            AmbiguousOffer => Code::AmbiguousPeer,
            NotPhysicalLan => Code::InvalidArgument,
            Conflict(_) => Code::Conflict,
        };
        return error(code, reason.to_string());
    }
    if err.is::<CidrError>() || err.is::<PoolError>() || err.is::<SelectorError>() {
        return error(Code::InvalidArgument, err.to_string());
    }
    if let Some(reason) = err.downcast_ref::<io::Error>()
        && reason.kind() == io::ErrorKind::InvalidInput
    {
        return error(Code::InvalidArgument, reason.to_string());
    }
    if matches!(
        err.downcast_ref::<PolicyError>(),
        Some(PolicyError::Rejected)
    ) {
        return error(
            Code::PermissionDenied,
            "the signed virtual-network policy rejected the operation",
        );
    }
    policy_failure("virtual-network operation failed")(err)
}

async fn acl_get(client: &NativeClient) -> ApiResult {
    let acl = local_acl(client, true, false).await?;
    let services = acl
        .services
        .into_iter()
        .map(|row| LocalApiServiceAclDto {
            service: row.service.as_str().to_owned(),
            enabled: row.enabled,
            peer_rules: row.peer_rules,
        })
        .collect();
    Ok(Response::Acl { services })
}

async fn set_peer_rule(
    client: &NativeClient,
    peer: VerifyingKey,
    service: Service,
    allowed: bool,
) -> ApiResult {
    client
        .set_local_service_peer_rule(service, peer, allowed)
        .await
        .map_err(failed("could not update the peer ACL"))?;
    Ok(Response::Ok)
}

async fn ensure_members_default_allow(client: &NativeClient, service: Service) {
    client.ensure_members_default_allow(service).await;
}

async fn set_service(
    client: &NativeClient,
    service: Service,
    enabled: bool,
    data_dir: &Path,
) -> ApiResult {
    let protocol = match service {
        Service::TcpForward => Some(Protocol::Tcp),
        Service::UdpForward => Some(Protocol::Udp),
        _ => None,
    };
    if let Some(protocol) = protocol {
        client
            .set_forwarding_master(protocol, enabled)
            .await
            .map_err(policy_failure("could not change the forwarding service"))?;
        if enabled {
            ensure_members_default_allow(client, service).await;
        }
        return Ok(Response::Ok);
    }

    // The notification runtime owns revocation even when the desktop bridge is detached.
    // On Linux an inactive receiver can still have persisted opt-in to clear.
    if service != Service::Notifications
        && !(cfg!(target_os = "linux") && service == Service::Files && !enabled)
    {
        let snapshot = client
            .local_service_snapshot(true, false)
            .await
            .map_err(failed("could not read service status"))?;
        if snapshot
            .state(service)
            .is_some_and(|state| state.configured == enabled)
        {
            if enabled {
                ensure_members_default_allow(client, service).await;
            }
            return Ok(Response::Ok);
        }
    }
    match (service, enabled) {
        (Service::Files, true) => {
            let directory = data_dir.join("received");
            tokio::fs::create_dir_all(&directory).await.map_err(|_| {
                error(
                    Code::Internal,
                    "could not create the host receive directory",
                )
            })?;
            client
                .enable_files(&directory)
                .await
                .map_err(failed("could not enable file receiving"))?;
            ensure_members_default_allow(client, service).await;
        }
        (Service::Files, false) => client
            .disable_files()
            .await
            .map_err(failed("could not disable file receiving"))?,
        (Service::Clipboard, true) => {
            client
                .enable_clipboard()
                .await
                .map_err(failed("could not enable clipboard access"))?;
            ensure_members_default_allow(client, service).await;
        }
        (Service::Clipboard, false) => client
            .disable_clipboard()
            .await
            .map_err(failed("could not disable clipboard access"))?,
        (Service::Notifications, true) => {
            client
                .enable_notifications()
                .await
                .map_err(failed("could not enable notification sync"))?;
            ensure_members_default_allow(client, service).await;
        }
        (Service::Notifications, false) => client
            .disable_notifications()
            .await
            .map_err(failed("could not disable notification sync"))?,
        (Service::Terminal, false) => {
            client
                .disable_terminal()
                .await
                .map_err(failed("could not disable terminal service"))?;
        }
        (Service::Web, false) => {
            client
                .disable_web()
                .await
                .map_err(failed("could not disable web service"))?;
        }
        (Service::DesktopInput, enabled) => {
            client
                .set_desktop_input_enabled(enabled)
                .await
                .map_err(failed("could not change desktop input access"))?;
            if enabled {
                ensure_members_default_allow(client, service).await;
            }
        }
        (Service::DesktopStream, false) => client
            .set_desktop_stream_host_enabled(false, None)
            .await
            .map_err(failed("could not disable desktop sharing"))?,
        _ => {
            return Err(error(
                Code::Unsupported,
                "this provider requires host-specific setup",
            ));
        }
    }
    Ok(Response::Ok)
}

fn acl_service(service: Service) -> AclService {
    ACL_SERVICES
        .iter()
        .find(|(_, native)| *native == service)
        .unwrap()
        .0
}

fn native_service(service: AclService) -> Service {
    ACL_SERVICES
        .iter()
        .find(|(wire, _)| *wire == service)
        .unwrap()
        .1
}

pub(super) async fn set_host_service_enabled(
    client: &NativeClient,
    service: AclService,
    enabled: bool,
    data_dir: &Path,
) -> ApiResult<()> {
    set_service(client, native_service(service), enabled, data_dir).await?;
    Ok(())
}

pub(super) async fn set_host_service_peer_rule(
    client: &NativeClient,
    service: AclService,
    peer: NodeId,
    allowed: bool,
) -> ApiResult<()> {
    set_peer_rule(client, key(peer)?, native_service(service), allowed).await?;
    Ok(())
}

async fn host_access(client: &NativeClient) -> ApiResult<Arc<service_policy::ServiceAccess>> {
    let runtime = client.runtime();
    runtime
        .require_ready()
        .map_err(failed("the node is not ready"))?;
    let node = runtime.node.lock().await;
    runtime
        .services
        .lock()
        .await
        .access_shared(&node)
        .map_err(failed("could not read service policy"))
}

fn local_peer_rules(rule: service_policy::ServiceRule) -> BTreeMap<NodeId, bool> {
    rule.allowed
        .into_iter()
        .map(|peer| (NodeId::from_bytes(*peer.as_bytes()), true))
        .chain(
            rule.denied
                .into_iter()
                .map(|peer| (NodeId::from_bytes(*peer.as_bytes()), false)),
        )
        .collect()
}

async fn local_acl(
    client: &NativeClient,
    clipboard_attached: bool,
    stream_supported: bool,
) -> ApiResult<LocalAclSnapshot> {
    let snapshot = client
        .local_service_snapshot(clipboard_attached, stream_supported)
        .await
        .map_err(failed("could not read service status"))?;
    let access = &snapshot.access;
    let services = ACL_SERVICES
        .into_iter()
        .map(|(service, native)| {
            // A guest has only its invited row; keep the full ACL matrix.
            let state = snapshot.state(native).unwrap_or_default();
            let rule = access.ledger.rule(access.local, native).rule;
            let members_default_allow = rule.members;
            AclServiceSummary {
                service,
                supported: state.supported,
                enabled: state.configured,
                active: Some(state.active),
                members_default_allow,
                peer_rules: local_peer_rules(rule),
            }
        })
        .collect();
    Ok(LocalAclSnapshot {
        provider: NodeId::from_bytes(*access.local.as_bytes()),
        services,
    })
}

fn remote_acl(access: &service_policy::ServiceAccess) -> RemoteAclSnapshot {
    let services = access
        .ledger
        .policies()
        .into_iter()
        .filter(|p| p.provider != access.local && access.member(p.provider))
        .map(|policy| {
            let declaration = access.current_declaration(policy.provider, policy.service);
            let allowed = policy.rule.allows_member(access.local);
            let members_default_allow = policy.rule.members;
            let peer_rules = local_peer_rules(policy.rule);
            RemoteAclServiceSummary {
                provider: NodeId::from_bytes(*policy.provider.as_bytes()),
                service: acl_service(policy.service),
                supported: declaration.map(|d| d.capable),
                enabled: declaration.map(|d| d.enabled),
                allowed,
                saved_revision: policy
                    .revision
                    .map(|id| DigestId::from_bytes(*id.as_bytes())),
                members_default_allow,
                peer_rules,
            }
        })
        .collect();
    RemoteAclSnapshot {
        subject: NodeId::from_bytes(*access.local.as_bytes()),
        services,
    }
}

pub(super) async fn query_remote_acl(client: &NativeClient) -> ApiResult<RemoteAclSnapshot> {
    Ok(remote_acl(&*host_access(client).await?))
}

pub(super) async fn set_host_remote_policy(
    client: &NativeClient,
    provider: &str,
    scope: &str,
    target: miocube_types::host_ipc::RemotePolicyTarget,
    allowed: bool,
    expected_revision: Option<DigestId>,
) -> ApiResult<()> {
    let provider = key(provider
        .parse()
        .map_err(|_| invalid("invalid provider ID"))?)?;
    let service = parse_service(scope)?;
    let access = host_access(client).await?;
    if provider == access.local || !access.member(provider) {
        return Err(invalid("provider must be a remote member"));
    }
    let stale = || {
        error(
            Code::Conflict,
            "provider policy changed; reload before editing",
        )
    };
    let expected = expected_revision.map(digest);
    let current = access.ledger.rule(provider, service);
    if current.revision != expected {
        return Err(stale());
    }
    let (previous, rule) = match target {
        miocube_types::host_ipc::RemotePolicyTarget::LocalHost => {
            let edit = access
                .ledger
                .edit_rule(
                    provider,
                    service,
                    expected,
                    service_policy::RuleTarget::Peer(access.local),
                    allowed,
                )
                .map_err(|reason| match reason {
                    PolicyError::StaleRevision => stale(),
                    _ => invalid("invalid provider policy edit"),
                })?;
            let service_policy::ServiceAction::SetRule { previous, rule, .. } = edit else {
                unreachable!("a rule edit always produces SetRule")
            };
            (previous, rule)
        }
        miocube_types::host_ipc::RemotePolicyTarget::Peer(peer_id) => {
            let peer_vk = key(peer_id)?;
            if peer_vk == provider || !access.member(peer_vk) {
                return Err(invalid("target peer must be another member of the network"));
            }
            let edit = access
                .ledger
                .edit_rule(
                    provider,
                    service,
                    expected,
                    service_policy::RuleTarget::Peer(peer_vk),
                    allowed,
                )
                .map_err(|reason| match reason {
                    PolicyError::StaleRevision => stale(),
                    _ => invalid("invalid provider policy edit"),
                })?;
            let service_policy::ServiceAction::SetRule { previous, rule, .. } = edit else {
                unreachable!("a rule edit always produces SetRule")
            };
            (previous, rule)
        }
        miocube_types::host_ipc::RemotePolicyTarget::AllMembers => {
            let mut rule = current.rule;
            if !service.guest_supported() {
                rule.guests = false;
            }
            rule.members = allowed;
            if allowed {
                rule.denied.clear();
            } else {
                rule.allowed.clear();
                for (member, _) in access.auth.nodes() {
                    if member != provider {
                        rule.denied.insert(member);
                    }
                }
            }
            (expected, rule)
        }
    };
    client
        .set_service_rule(provider, service, previous, rule)
        .await
        .map_err(|err| match err.downcast_ref::<PolicyError>() {
            Some(PolicyError::StaleRevision) => stale(),
            _ => policy_failure("could not save the remote provider policy")(err),
        })?;
    Ok(())
}

fn serve_failure(message: &'static str) -> impl FnOnce(ClientError) -> Failure {
    move |err| match err.downcast_ref::<ServeRuleError>() {
        Some(ServeRuleError::DuplicateRule) => error(Code::Conflict, "serve target already exists"),
        Some(ServeRuleError::UnknownRule) => {
            error(Code::NotFound, "serve target is not registered")
        }
        Some(ServeRuleError::InvalidRule | ServeRuleError::TooManyRules) => {
            invalid("invalid serve target or whitelist is full")
        }
        None => policy_failure(message)(err),
    }
}

async fn add_serve_rule(
    client: &NativeClient,
    protocol: Protocol,
    target: SocketAddr,
    label: Option<&str>,
    allowed_peers: BTreeSet<VerifyingKey>,
) -> ApiResult<()> {
    client
        .update_serve_config(ServeEdit::Add {
            protocol,
            target,
            label,
            allowed_peers,
        })
        .await
        .map_err(serve_failure("could not add the serve target"))?;
    Ok(())
}

pub(super) async fn add_host_serve_rule(
    client: &NativeClient,
    target: &str,
    label: Option<&str>,
    allowed_peers: &[NodeId],
) -> ApiResult<()> {
    let (protocol, address) = parse_serve_target(target)?;
    let snapshot = remote_members(client).await?;
    let candidates: BTreeSet<_> = peer_candidates(&snapshot).map(|(id, _)| id).collect();
    let allowed = allowed_peers
        .iter()
        .map(|id| {
            if candidates.contains(id) {
                key(*id)
            } else {
                Err(error(Code::PeerNotFound, "peer is not a remote member"))
            }
        })
        .collect::<ApiResult<BTreeSet<_>>>()?;
    add_serve_rule(client, protocol, address, label, allowed).await
}

pub(super) async fn set_host_serve_rule_enabled(
    client: &NativeClient,
    id: &str,
    enabled: bool,
) -> ApiResult<()> {
    client
        .update_serve_config(ServeEdit::SetEnabled { id, enabled })
        .await
        .map_err(serve_failure("could not change the serve target"))?;
    Ok(())
}

pub(super) async fn remove_host_serve_rule(client: &NativeClient, id: &str) -> ApiResult<()> {
    client
        .update_serve_config(ServeEdit::Remove(id))
        .await
        .map_err(serve_failure("could not remove the serve target"))?;
    Ok(())
}

fn list_forwards(client: &NativeClient) -> ApiResult<Vec<ForwardRuleSummary>> {
    let status = client.forwarding_status();
    status["listeners"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|listener| listener["running"] == true)
        .map(|entry| forward_entry(entry, None))
        .collect()
}

pub(super) async fn prepare_host_forward(
    client: Arc<NativeClient>,
    peer: NodeId,
    bind: &str,
    target: &str,
    protocol: &str,
) -> ApiResult<(ForwardRuleSummary, streams::NativeStream)> {
    let (bind, target, protocol) = forward_args(bind, target, protocol)?;
    let result = start_forward(&client, peer, bind, target, protocol).await?;
    let rollback = streams::NativeStream::forward(client, native_id(&result)?);
    Ok((forward_entry(&result, Some(peer))?, rollback))
}

pub(super) async fn start_host_forward(
    client: Arc<NativeClient>,
    peer: NodeId,
    bind: &str,
    target: &str,
    protocol: ForwardProtocol,
) -> ApiResult<ForwardRuleSummary> {
    let (entry, mut rollback) =
        prepare_host_forward(client, peer, bind, target, protocol.as_str()).await?;
    rollback.disarm();
    Ok(entry)
}

pub(super) async fn stop_host_forward(client: &NativeClient, id: &str) -> ApiResult<()> {
    client
        .stop_forwarding(id)
        .await
        .map_err(|_| error(Code::NotFound, "forward is not active"))?;
    Ok(())
}

pub async fn read_host_features(
    client: &NativeClient,
    clipboard_attached: bool,
    stream_supported: bool,
) -> HostFeaturesSnapshot {
    // All sections describe the same issuer, even if a migration is ready to switch.
    let _transition = client.migration.transition.lock().await;
    let access = host_access(client).await.ok();
    let (local_acl, remote_acl, guests) = if let Some(access) = &access {
        (
            local_acl(client, clipboard_attached, stream_supported)
                .await
                .ok(),
            Some(remote_acl(access)),
            guest_inventory(client, access).await.ok(),
        )
    } else {
        (None, None, None)
    };
    let network_policy = client.network_policy_snapshot().await.ok();
    let local_network_prefs = Some(client.local_network_prefs());
    let daily_subprefs = Some(client.daily_service_subprefs().await);
    HostFeaturesSnapshot {
        local_acl,
        remote_acl,
        serve_rules: Some(client.serve_rule_summaries()),
        forward_rules: list_forwards(client).ok(),
        guests,
        network_policy,
        local_network_prefs,
        daily_subprefs,
        web_origins: client.web_origins(),
        web_trust_roots_pem: client.web_trust_roots_pem(),
        terminal_provider: Some(client.terminal_provider_config()),
    }
}

fn precode_id(token: &[u8]) -> DigestId {
    // The durable local ledger stores a random bearer token. Only this
    // one-way identifier leaves the ledger, even for CLI-issued precodes.
    DigestId::from_bytes(*Hash::digest(token).as_bytes())
}

fn precode_note_path(node_dir: &Path, id: DigestId) -> PathBuf {
    node_dir.join(format!("precode-note-{id}.txt"))
}

// Notes are immutable, create-only profile files. Scope both hits and
// misses to the owning runtime. Do not cache grants, expiry or usage counts.
#[derive(Default)]
struct Notes {
    revision: u64,
    owner: std::sync::Weak<crate::native_client::NativeClientRuntime>,
    entries: BTreeMap<PathBuf, Option<String>>,
}

static NOTES: std::sync::LazyLock<Mutex<Notes>> = std::sync::LazyLock::new(Default::default);

async fn read_notes(
    runtime: &Arc<crate::native_client::NativeClientRuntime>,
    paths: Vec<PathBuf>,
) -> ApiResult<Vec<Option<String>>> {
    let owner = Arc::downgrade(runtime);
    let mut values = vec![None; paths.len()];
    let mut missing = Vec::new();
    let revision = {
        let mut notes = NOTES.lock().unwrap();
        if !notes.owner.ptr_eq(&owner) {
            notes.owner = owner.clone();
            notes.entries.clear();
        }
        for (index, path) in paths.into_iter().enumerate() {
            if let Some(value) = notes.entries.get(&path) {
                values[index] = value.clone();
            } else {
                missing.push((index, path));
            }
        }
        notes.revision
    };
    if missing.is_empty() {
        return Ok(values);
    }
    tokio::task::spawn_blocking(move || {
        for (index, path) in missing {
            let value = match fs::read_to_string(&path) {
                Ok(value) => Some(value),
                Err(err) if err.kind() == io::ErrorKind::NotFound => None,
                Err(_) => return Err(error(Code::Internal, "could not read the inventory note")),
            };
            let mut notes = NOTES.lock().unwrap();
            if notes.owner.ptr_eq(&owner)
                && notes.revision == revision
                && notes.entries.len() < 4096
                && value.as_ref().is_none_or(|text| text.len() <= 1024)
            {
                notes.entries.insert(path, value.clone());
            }
            values[index] = value;
        }
        Ok(values)
    })
    .await
    .map_err(|_| error(Code::Internal, "inventory note reader stopped"))?
}

async fn write_note(path: PathBuf, note: String) -> ApiResult<()> {
    tokio::task::spawn_blocking(move || {
        let result = crate::native_files::write_private_new_atomic(&path, note.as_bytes());
        let mut notes = NOTES.lock().unwrap();
        notes.revision = notes.revision.wrapping_add(1);
        notes.entries.remove(&path);
        result
    })
    .await
    .ok()
    .and_then(Result::ok)
    .ok_or_else(|| error(Code::Internal, "could not save the inventory note"))
}

pub(super) async fn create_host_precode(
    client: &NativeClient,
    note: Option<String>,
    ttl_secs: u64,
    max_uses: u32,
) -> ApiResult<UserControlResponse> {
    if max_uses == 0 {
        return Err(invalid("precode uses must be nonzero"));
    }
    let note = note
        .as_deref()
        .map(str::trim)
        .filter(|note| !note.is_empty());
    if note.is_some_and(|note| note.len() > 256 || note.chars().any(char::is_control)) {
        return Err(invalid(
            "precode note must be at most 256 bytes without control characters",
        ));
    }
    let invitation = client
        .issue_precode(expiry(ttl_secs)?, Some(u64::from(max_uses)))
        .await
        .map_err(failed("could not issue the precode"))?;
    let token = invitation.precode_bytes().ok().flatten().ok_or_else(|| {
        error(
            Code::Internal,
            "issued invitation does not contain a precode",
        )
    })?;
    let id = precode_id(&token[96..]);
    if let Some(note) = note {
        let directory = client.runtime().node.lock().await.directory.clone();
        if let Err(failure) = write_note(precode_note_path(&directory, id), note.to_owned()).await {
            client.revoke_precode(&invitation).await.map_err(failed(
                "could not revoke the precode after a note save failure",
            ))?;
            return Err(failure);
        }
    }
    Ok(UserControlResponse::PrecodeCreated {
        id,
        invitation_text: secret_invitation(&invitation)?,
    })
}

pub(super) async fn revoke_host_precode(client: &NativeClient, id: DigestId) -> ApiResult<()> {
    let runtime = client.runtime();
    runtime
        .require_ready()
        .map_err(failed("the node is not ready"))?;
    let node = runtime.node.lock().await;
    let tokens = sqlx::query_scalar::<_, Vec<u8>>("SELECT token FROM precodes")
        .fetch_all(&node.store.pool)
        .await
        .map_err(|_| error(Code::Internal, "could not read precodes"))?;
    let tokens = Zeroizing::new(tokens);
    let token = tokens
        .iter()
        .find(|token| precode_id(token) == id)
        .ok_or_else(|| error(Code::NotFound, "precode does not exist"))?;
    let invitation = node
        .manual_invitation()
        .map_err(|_| error(Code::PermissionDenied, "this node cannot revoke precodes"))?;
    let code = precode_from_token(invitation, token)?;
    node.revoke_precode(&code)
        .await
        .map_err(|_| error(Code::Internal, "could not revoke the precode"))
}

fn precode_from_token(
    invitation: crate::manual_admission::ManualInvitation,
    token: &[u8],
) -> ApiResult<crate::precode::Precode> {
    if token.len() != 32 {
        return Err(error(Code::Internal, "invalid saved precode token"));
    }
    let mut encoded = Zeroizing::new([0; 128]);
    encoded[..96].copy_from_slice(&invitation.encode());
    encoded[96..].copy_from_slice(token);
    crate::precode::Precode::decode(&encoded)
        .map_err(|_| error(Code::Internal, "invalid saved precode"))
}

/// The host supplies its installed run ID after authorizing this read. Never
/// use the caller's query as evidence of which runtime produced the rows.
pub async fn list_precodes(
    client: &NativeClient,
    run_id: NodeRunId,
    query: PrecodeQuery,
) -> ApiResult<PrecodePage> {
    if query.run_id != run_id {
        return Err(error(Code::Conflict, "node restarted; refresh precodes"));
    }
    let runtime = client.runtime();
    runtime
        .require_ready()
        .map_err(failed("the node is not ready"))?;
    let (directory, mut summaries) = {
        let node = runtime.node.lock().await;
        let failure = |_| error(Code::Internal, "could not read precodes");
        // Project the same receipt consistency predicate as precode_usage_status
        // in one SQLite snapshot, rather than issuing another query per token.
        let rows = sqlx::query(
            "SELECT token, origin, expires, max_uses, used, revoked,
                    NOT stopped AND used>=0
                    AND used=(SELECT count(*) FROM precode_redemptions r WHERE r.token=precodes.token)
                    AND NOT EXISTS (
                        SELECT 1 FROM precode_redemptions r
                        LEFT JOIN admission_deliveries d
                        ON d.applicant=r.applicant AND d.request_id=r.request_id
                        WHERE r.token=precodes.token AND (d.authorization IS NULL OR d.phase<1)
                    ) AS trusted
             FROM precodes ORDER BY rowid DESC",
        )
        .fetch_all(&node.store.pool)
        .await
        .map_err(failure)?;
        let invitation = node.manual_invitation().ok();
        let redeemer = node.node_key.verifying_key();
        let now = service_policy::now();
        let mut summaries = Vec::with_capacity(rows.len());
        for row in rows {
            let token = Zeroizing::new(row.try_get::<Vec<u8>, _>("token").map_err(failure)?);
            let origin: Vec<u8> = row.try_get("origin").map_err(failure)?;
            let issuer_authorized = <[u8; 32]>::try_from(origin).is_ok_and(|origin| {
                node.store
                    .administrator_authorization_valid(Hash::from_bytes(origin), redeemer)
            });
            let expires = u64::try_from(row.try_get::<i64, _>("expires").map_err(failure)?)
                .map_err(|_| error(Code::Internal, "invalid saved precode expiry"))?;
            let max_uses = row
                .try_get::<Option<i64>, _>("max_uses")
                .map_err(failure)?
                .and_then(|limit| u64::try_from(limit).ok());
            let saved_uses = u64::try_from(row.try_get::<i64, _>("used").map_err(failure)?).ok();
            let revoked: bool = row.try_get("revoked").map_err(failure)?;
            let count_trusted = if let Some(invitation) = invitation {
                precode_from_token(invitation, &token)?;
                row.try_get::<bool, _>("trusted").map_err(failure)?
            } else {
                false
            };
            let state = if revoked {
                PrecodeState::Revoked
            } else if expires <= now {
                PrecodeState::Expired
            } else if !count_trusted || !issuer_authorized {
                PrecodeState::Stopped
            } else if max_uses
                .zip(saved_uses)
                .is_some_and(|(max, used)| used >= max)
            {
                PrecodeState::Exhausted
            } else {
                PrecodeState::Active
            };
            summaries.push(PrecodeSummary {
                id: precode_id(&token),
                redeemer: NodeId::from_bytes(*redeemer.as_bytes()),
                note: None,
                expires_at_unix_ms: expires.saturating_mul(1000),
                max_uses,
                saved_uses,
                count_trusted,
                state,
            });
        }
        (node.directory.clone(), summaries)
    };
    let paths = summaries
        .iter()
        .map(|summary| precode_note_path(&directory, summary.id))
        .collect();
    for (summary, note) in summaries.iter_mut().zip(read_notes(&runtime, paths).await?) {
        summary.note = note;
    }
    crate::node_control_backup::precode_page(query, run_id, &summaries)
        .map_err(|code| error(code, "could not read precode page; refresh the inventory"))
}

fn guest_alias_path(node_dir: &Path, invitation: Hash) -> PathBuf {
    node_dir.join(format!("guest-alias-{invitation}.txt"))
}

async fn invite_guests(
    client: &NativeClient,
    alias: Option<&str>,
    services: &[String],
    ttl_secs: u64,
) -> ApiResult {
    if services.is_empty() {
        return Err(invalid("at least one guest service is required"));
    }
    // Reserve room before committing any grants: even rejected entries echo the
    // service name (up to six bytes per escaped byte) and carry an error.
    let guest_services = ACL_SERVICES
        .iter()
        .filter(|(_, service)| service.guest_supported())
        .count();
    let max_links = services.len().min(guest_services);
    let link_bytes = max_links * crate::client_invitation::MAX_INVITATION_BYTES * 2;
    let result_bytes = services
        .iter()
        .map(|name| 512 + 6 * name.len())
        .sum::<usize>();
    if link_bytes + result_bytes + 1024 > MAX_FRAME_BYTES {
        return Err(invalid("guest batch is too large for a LocalAPI response"));
    }
    let _transition = client.migration.transition.lock().await;
    let mut seen = BTreeSet::new();
    let mut outcomes = Vec::with_capacity(services.len());
    for scope in services {
        // Record attempts, not just successes: a duplicate must never retry a write.
        let result = if seen.insert(scope) {
            issue_guest(client, alias, scope, ttl_secs).await
        } else {
            Err(invalid(
                "duplicate service; only the first occurrence is processed",
            ))
        };
        outcomes.push(match result {
            Ok(invitation) => LocalApiGuestOutcome::Issued(invitation),
            Err(Failure(code, message)) => LocalApiGuestOutcome::Rejected {
                service: scope.clone(),
                code,
                message,
            },
        });
    }
    Ok(Response::GuestInvitations { outcomes })
}

pub(super) async fn create_host_guest(
    client: &NativeClient,
    alias: Option<String>,
    services: Vec<String>,
    ttl_secs: u64,
) -> ApiResult<UserControlResponse> {
    let [scope] = services.as_slice() else {
        return Err(invalid(
            "a guest invitation must name exactly one supported service",
        ));
    };
    let _transition = client.migration.transition.lock().await;
    let issued = issue_guest(client, alias.as_deref(), scope, ttl_secs).await?;
    Ok(UserControlResponse::GuestInvitationCreated {
        invitation_text: issued.invitation_text,
        guest_id: issued.guest_id,
        expires_at_unix_ms: issued.expires_at_unix_ms,
    })
}

// Caller holds the migration transition through issuance, note persistence and rollback.
async fn issue_guest(
    client: &NativeClient,
    alias: Option<&str>,
    scope: &str,
    ttl_secs: u64,
) -> ApiResult<LocalApiGuestInvitation> {
    let service = parse_service(scope)?;
    if !service.guest_supported() {
        return Err(invalid("this service does not support guest invitations"));
    }
    let alias = alias.map(str::trim).filter(|alias| !alias.is_empty());
    if let Some(alias) = alias {
        DeviceAlias::new(alias).map_err(|_| invalid("invalid guest alias"))?;
    }
    let expires = expiry(ttl_secs)?;
    let expires_at_unix_ms = expires
        .checked_mul(1000)
        .ok_or_else(|| invalid("guest TTL is out of range"))?;
    let invitation = client
        .issue_service_guest(client.address(), service, expires)
        .await
        .map_err(guest_issue_failure)?;
    let id = invitation.id();
    if let Some(alias) = alias {
        save_guest_note(client, id, alias).await?;
    }
    Ok(LocalApiGuestInvitation {
        service: scope.to_owned(),
        invitation_text: invitation
            .text()
            .map_err(|_| error(Code::Internal, "could not encode the guest invitation"))?
            .into(),
        guest_id: id.to_string(),
        expires_at_unix_ms,
    })
}

// The caller holds the migration transition, including rollback on write failure.
pub(super) async fn save_guest_note(client: &NativeClient, id: Hash, note: &str) -> ApiResult<()> {
    let directory = client.runtime().node.lock().await.directory.clone();
    if let Err(failure) = write_note(guest_alias_path(&directory, id), note.to_owned()).await {
        client.revoke_guest(id).await.map_err(|_| {
            error(
                Code::Internal,
                format!("could not save the alias or revoke guest {id}; check the guest inventory"),
            )
        })?;
        return Err(failure);
    }
    Ok(())
}

fn guest_issue_failure(err: ClientError) -> Failure {
    // The native commit checks the effective rule under the writer lock.
    // Only expose known rejection reasons, never arbitrary SDK diagnostics.
    if let Some(PolicyError::Rejected) = err.downcast_ref::<PolicyError>() {
        return error(
            Code::PermissionDenied,
            "signed service policy rejected the invitation",
        );
    }
    match err.to_string().as_str() {
        reason @ "guest sharing disabled by effective rule" => {
            error(Code::PermissionDenied, reason)
        }
        reason @ "guest deadline must be in the future" => error(Code::InvalidArgument, reason),
        _ => failed("could not issue the guest invitation")(err),
    }
}

// The access snapshot, issuer directory, and note cache must use the same runtime.
async fn guest_inventory(
    client: &NativeClient,
    access: &service_policy::ServiceAccess,
) -> ApiResult<Vec<GuestSummary>> {
    let runtime = client.runtime();
    let directory = runtime.node.lock().await.directory.clone();
    let mut guests = Vec::new();
    let mut paths = Vec::new();
    for (grant, active) in access.managed_guests() {
        paths.push(guest_alias_path(&directory, grant.invitation));
        guests.push(GuestSummary {
            id: DigestId::from_bytes(*grant.invitation.as_bytes()),
            node: grant.guest.map(|node| NodeId::from_bytes(*node.as_bytes())),
            alias: None,
            provider: NodeId::from_bytes(*grant.provider.as_bytes()),
            service: acl_service(grant.service),
            expires_at_unix_ms: grant.expires.saturating_mul(1000),
            active,
            ended: grant.ended,
        });
    }
    let aliases = read_notes(&runtime, paths).await?;
    for (guest, alias) in guests.iter_mut().zip(aliases) {
        guest.alias = alias;
    }
    Ok(guests)
}

pub(crate) async fn list_host_guests(client: &NativeClient) -> ApiResult<Vec<GuestSummary>> {
    let _transition = client.migration.transition.lock().await;
    guest_inventory(client, &*host_access(client).await?).await
}

pub(super) async fn revoke_host_guest(client: &NativeClient, id: DigestId) -> ApiResult<()> {
    let access = host_access(client).await?;
    let grant = access
        .managed_guest(digest(id))
        .ok_or_else(|| error(Code::NotFound, "guest does not exist"))?;
    if !grant.ended {
        if !access
            .guest_inventory_at(service_policy::now())
            .any(|row| row.grant.invitation == grant.invitation && row.can_revoke)
        {
            return Err(error(
                Code::Conflict,
                "guest invitation is no longer revocable",
            ));
        }
        client
            .revoke_guest(grant.invitation)
            .await
            .map_err(failed("could not revoke the guest"))?;
    }
    Ok(())
}

fn parse_serve_target(value: &str) -> ApiResult<(Protocol, SocketAddr)> {
    let (protocol, target) = match value.split_once("://") {
        None => (Protocol::Tcp, value),
        Some(("tcp", target)) => (Protocol::Tcp, target),
        Some(("udp", target)) => (Protocol::Udp, target),
        _ => return Err(invalid("serve target must select TCP or UDP")),
    };
    let target: SocketAddr = target
        .parse()
        .map_err(|_| invalid("expected a numeric serve socket address"))?;
    if !target.ip().is_loopback() || target.port() == 0 {
        return Err(invalid(
            "serve targets must be nonzero loopback socket addresses",
        ));
    }
    Ok((protocol, target))
}

fn forward_args(
    bind: &str,
    target: &str,
    protocol: &str,
) -> ApiResult<(SocketAddr, SocketAddr, Protocol)> {
    let protocol = match protocol {
        "tcp" => Protocol::Tcp,
        "udp" => Protocol::Udp,
        _ => return Err(invalid("forward protocol must be tcp or udp")),
    };
    let bind: SocketAddr = bind
        .parse()
        .map_err(|_| invalid("expected a numeric forward bind address"))?;
    let target: SocketAddr = target
        .parse()
        .map_err(|_| invalid("expected a numeric forward target address"))?;
    if !bind.ip().is_loopback() || !target.ip().is_loopback() || target.port() == 0 {
        return Err(invalid(
            "forward bind and target must use loopback; the target port must be nonzero",
        ));
    }
    Ok((bind, target, protocol))
}

pub(super) fn provider_config_failure(message: &'static str) -> impl FnOnce(ClientError) -> Failure {
    move |err| {
        if err
            .downcast_ref::<io::Error>()
            .is_some_and(|io_err| io_err.kind() == io::ErrorKind::InvalidInput)
        {
            return error(Code::InvalidArgument, err.to_string());
        }
        policy_failure(message)(err)
    }
}

pub(super) fn open_web_proxy_failure(err: ClientError) -> Failure {
    if err
        .downcast_ref::<io::Error>()
        .is_some_and(|io_err| io_err.kind() == io::ErrorKind::InvalidInput)
    {
        return error(Code::InvalidArgument, err.to_string());
    }
    failed("could not open web proxy")(err)
}

fn is_addr_in_use(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(source) = current {
        if source
            .downcast_ref::<io::Error>()
            .is_some_and(|io_err| io_err.kind() == io::ErrorKind::AddrInUse)
        {
            return true;
        }
        current = source.source();
    }
    false
}

async fn start_forward(
    client: &NativeClient,
    peer: NodeId,
    bind: SocketAddr,
    target: SocketAddr,
    protocol: Protocol,
) -> ApiResult<serde_json::Value> {
    client
        .start_forwarding(EndpointAddr::new(endpoint(peer)?), protocol, target, bind)
        .await
        .map_err(|err| {
            if is_addr_in_use(err.as_ref()) {
                error(
                    Code::Conflict,
                    format!("local bind address {bind} is already in use"),
                )
            } else {
                error(
                    Code::Conflict,
                    "could not bind the listener or forwarding access was denied",
                )
            }
        })
}

pub(super) fn native_id(value: &serde_json::Value) -> ApiResult<String> {
    value["id"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| error(Code::Internal, "native service did not return a handle"))
}

fn forward_entry(
    value: &serde_json::Value,
    peer: Option<NodeId>,
) -> ApiResult<LocalApiForwardEntryDto> {
    let invalid_status = || error(Code::Internal, "invalid native forwarding status");
    let last_error = value["counters"]["last_error"]
        .as_str()
        .or_else(|| value["last_error"].as_str())
        .map(str::to_owned);
    Ok(LocalApiForwardEntryDto {
        id: native_id(value)?,
        peer: match peer {
            Some(peer) => peer,
            None => value["peer"]
                .as_str()
                .and_then(|id| id.parse().ok())
                .ok_or_else(invalid_status)?,
        },
        bind_addr: value["listen"]
            .as_str()
            .ok_or_else(invalid_status)?
            .to_owned(),
        target: value["target"]
            .as_str()
            .ok_or_else(invalid_status)?
            .to_owned(),
        protocol: value["protocol"]
            .as_str()
            .ok_or_else(invalid_status)?
            .to_owned(),
        last_error,
    })
}

/// Forget an outgoing record, never cancel the current transfer as a side effect.
pub fn abandon_file(client: &NativeClient, task_id: &str) -> ApiResult {
    use crate::file_transfer::FileError;

    client
        .abandon_file(task_id)
        .map_err(|err| match err.downcast_ref::<FileError>() {
            Some(FileError::UnknownTask) => error(Code::NotFound, "send task does not exist"),
            Some(FileError::Busy | FileError::InvalidFile) => {
                error(Code::Conflict, "file task cannot be abandoned")
            }
            _ => failed("could not forget the file transfer")(err),
        })?;
    Ok(Response::Ok)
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

fn require_confirmation(confirmed: bool, message: &'static str) -> ApiResult<()> {
    if confirmed {
        Ok(())
    } else {
        Err(error(Code::ConfirmationRequired, message))
    }
}

/// Run an Admin-authorized leave on the generation selected by the host.
/// An ended guest still owns its invitation and can retry the same delivery.
pub async fn leave_network(client: &NativeClient, confirm: bool) -> ApiResult {
    require_confirmation(confirm, "confirm leaving the network")?;
    if let Some(receipt) = client
        .end_guest_if_present()
        .await
        .map_err(failed("could not end the guest session"))?
    {
        return Ok(Response::GuestEnded(receipt));
    }
    let operation = device_action(
        client,
        DeviceAction::Leave,
        key(crate::protocol_types::node_id(client.address().id))?,
    )
    .await?;
    Ok(Response::MemberLeft { operation })
}

/// Query an exact pending operation for an authorized management UI. A
/// candidate is a member, not evidence that the peer holds the credential.
pub async fn confirmation_routes(
    client: &NativeClient,
    operation: DigestId,
) -> ApiResult<crate::device_operation::ConfirmationRoutes> {
    let runtime = client.runtime();
    runtime
        .require_ready()
        .map_err(failed("the node is not ready"))?;
    let node = runtime.node.lock().await;
    let journal = crate::native_device_management::load(&node)
        .map_err(failed("could not read device operations"))?;
    journal
        .get(digest(operation))
        .map_err(|_| error(Code::NotFound, "device operation not found"))?
        .confirmation_routes(
            &node.store.authorization(),
            node.status().node_id,
            node.directory.join("genesis.credential").exists(),
        )
        .map_err(|_| error(Code::Conflict, "operation is not awaiting confirmation"))
}

async fn device_action(
    client: &NativeClient,
    action: DeviceAction,
    target: VerifyingKey,
) -> ApiResult<DigestId> {
    let proposal = client
        .propose_device_operation(action, target)
        .await
        .map_err(failed("could not propose the device operation"))?;
    let id: Hash = serde_json::from_value(proposal["operation"]["id"].clone()).map_err(|_| {
        error(
            Code::Internal,
            "native device operation did not return a handle",
        )
    })?;
    if proposal["requires_genesis"] == true {
        let routes = confirmation_routes(client, DigestId::from_bytes(*id.as_bytes())).await?;
        if !routes.confirm_here {
            return Err(error(
                Code::ConfirmationRequired,
                format!(
                    "operation {id} saved; request genesis confirmation from a member holding the credential"
                ),
            ));
        }
        client.confirm_device_operation(id).await.map_err(failed(
            "could not confirm the operation with the held genesis credential",
        ))?;
    } else {
        client
            .execute_device_operation(id)
            .await
            .map_err(failed("could not apply the device operation"))?;
    }
    Ok(DigestId::from_bytes(*id.as_bytes()))
}

async fn strong_remove(client: &NativeClient, peer: VerifyingKey) -> ApiResult {
    let runtime = client.runtime();
    runtime
        .require_ready()
        .map_err(failed("node is not ready to remove a member"))?;
    let progress = {
        let mut node = runtime.node.lock().await;
        let mut session = node.begin_management_session();
        let credential = node.saved_genesis_credential().map_err(|_| {
            error(
                Code::ConfirmationRequired,
                "strong removal requires the held genesis credential",
            )
        })?;
        let action = ManagementAction::RemoveMember(peer);
        let role = node
            .status()
            .members
            .into_iter()
            .find(|(member, _)| *member == peer)
            .map(|(_, access)| access);
        if action.requires_genesis(role) {
            let confirmation = node.saved_genesis_credential().map_err(|_| {
                error(
                    Code::ConfirmationRequired,
                    "administrator removal requires the held genesis credential",
                )
            })?;
            node.confirm_genesis_action(
                &mut session,
                confirmation,
                action,
                Duration::from_secs(30),
            )
            .map_err(|_| error(Code::Conflict, "could not confirm the exact member removal"))?;
        }
        let progress = node
            .remove_member_and_rotate(&mut session, peer, credential)
            .await
            .map_err(|_| {
                error(
                    Code::Conflict,
                    "strong removal did not finish; check membership and rotation status",
                )
            })?;
        runtime
            .services
            .lock()
            .await
            .refresh_access(&node, &runtime.files)
            .await
            .map_err(failed("member removed; could not refresh service access"))?;
        progress
    };
    client
        .confirm_admission_rotation(progress.id, None)
        .await
        .map_err(|_| {
            error(
                Code::Conflict,
                "member removed; confirm the pending rotation to finish",
            )
        })?;
    Ok(Response::Ok)
}

fn migration_progress(
    progress: crate::native_client::NativeMigrationProgress,
) -> LocalApiMigrationProgressDto {
    use crate::{native_client::SourceExit, network_migration::MigrationPhase};

    LocalApiMigrationProgressDto {
        phase: match progress.phase {
            MigrationPhase::Cancelling => LocalApiMigrationPhase::Cancelling,
            MigrationPhase::Cancelled => LocalApiMigrationPhase::Cancelled,
            MigrationPhase::Preparing => LocalApiMigrationPhase::Preparing,
            MigrationPhase::PendingMaterials => LocalApiMigrationPhase::PendingMaterials,
            MigrationPhase::MaterialsSaved => LocalApiMigrationPhase::MaterialsSaved,
            MigrationPhase::Validated => LocalApiMigrationPhase::Validated,
            MigrationPhase::Switched => LocalApiMigrationPhase::Switched,
            MigrationPhase::SourceExited => LocalApiMigrationPhase::SourceExited,
        },
        destination: progress.destination.into(),
        source_exit: match progress.source_exit {
            SourceExit::NotStarted => LocalApiSourceExit::NotStarted,
            SourceExit::GenesisConfirmationRequired => {
                LocalApiSourceExit::GenesisConfirmationRequired
            }
            SourceExit::PendingDelivery { record } => LocalApiSourceExit::PendingDelivery {
                record: DigestId::from_bytes(*record.as_bytes()),
            },
            SourceExit::Delivered { record, recipient } => LocalApiSourceExit::Delivered {
                record: DigestId::from_bytes(*record.as_bytes()),
                recipient: crate::protocol_types::verifying_key_id(recipient),
            },
            SourceExit::MembershipAlreadyEnded => LocalApiSourceExit::MembershipAlreadyEnded,
        },
    }
}

fn rotation_progress(
    status: crate::admission_rotation::RotationStatus,
) -> LocalApiRotationProgressDto {
    use crate::{
        admission_rotation::RotationStage, admission_rotation_wire::RotationInitiatorConfirmation,
        protocol_types::verifying_key_id,
    };

    let progress = status.progress;
    let confirmation = match status.confirmation {
        RotationInitiatorConfirmation::NotApplicable => LocalApiRotationConfirmation::NotApplicable,
        RotationInitiatorConfirmation::Unavailable => LocalApiRotationConfirmation::Unavailable,
        RotationInitiatorConfirmation::Required(id) if id == progress.id => {
            LocalApiRotationConfirmation::Required
        }
        RotationInitiatorConfirmation::Confirmed(id) if id == progress.id => {
            LocalApiRotationConfirmation::Confirmed
        }
        _ => LocalApiRotationConfirmation::Unavailable,
    };
    LocalApiRotationProgressDto {
        id: progress.id,
        initiator: verifying_key_id(progress.initiator),
        pending_peers: progress.waiting_members().map(verifying_key_id).collect(),
        // Native keeps activation pending in Distributing until the active
        // credential has switched. Its signed decision no longer needs consent.
        phase: match progress.stage {
            RotationStage::Distributing => LocalApiRotationPhase::Distributing,
            RotationStage::Complete => LocalApiRotationPhase::Complete,
        },
        confirmation,
    }
}

async fn admin(client: &NativeClient, action: &LocalApiAdminAction) -> ApiResult {
    let result = match action {
        LocalApiAdminAction::ReplacementStatus
        | LocalApiAdminAction::FinalizeReplacement { .. }
        | LocalApiAdminAction::AbortReplacement { .. } => {
            unreachable!("replacement belongs to the host lifecycle")
        }
        LocalApiAdminAction::RoleSet { peer, role } => {
            let peer = key(resolve(client, peer).await?)?;
            let action = match role {
                MemberRoleDto::Administrator => DeviceAction::AppointAdministrator,
                MemberRoleDto::Member => DeviceAction::DemoteAdministrator,
            };
            device_action(client, action, peer).await?;
            return Ok(Response::Ok);
        }
        LocalApiAdminAction::StrongRemove { peer, confirm } => {
            require_confirmation(*confirm, "confirm strong device removal")?;
            let peer = key(resolve(client, peer).await?)?;
            return strong_remove(client, peer).await;
        }
        LocalApiAdminAction::CustodyStatus => {
            let result = client
                .credential_custody()
                .await
                .map_err(failed("could not read credential custody"))?;
            let holds_genesis = result["holds_genesis"] == true;
            LocalApiAdminResult::CustodyStatus {
                holder: holds_genesis
                    .then(|| VerifyingKeyId::from_bytes(*client.address().id.as_bytes())),
                holds_genesis,
            }
        }
        LocalApiAdminAction::RotationStatus => LocalApiAdminResult::RotationStatus {
            progress: client
                .rotation_status()
                .await
                .map_err(|_| error(Code::Internal, "could not read rotation progress"))?
                .map(rotation_progress),
        },
        LocalApiAdminAction::RotationConfirm { id } => {
            client
                .confirm_pending_admission_rotation(*id)
                .await
                .map_err(|err| {
                    match err.downcast_ref::<crate::admission_rotation::RotationError>() {
                        Some(crate::admission_rotation::RotationError::Rejected) => error(
                            Code::Conflict,
                            "this node cannot confirm the specified pending rotation",
                        ),
                        _ => failed("could not confirm admission-secret rotation")(err),
                    }
                })?;
            return Ok(Response::Ok);
        }
        LocalApiAdminAction::RotationTrigger => {
            client
                .begin_admission_rotation(None)
                .await
                .map_err(failed("could not start admission-secret rotation"))?;
            return Ok(Response::Ok);
        }
        LocalApiAdminAction::MigrationStatus => LocalApiAdminResult::MigrationStatus {
            progress: client.migration_progress().map(migration_progress),
        },
    };
    Ok(Response::AdminAction { result })
}

#[cfg(test)]
#[tokio::test]
async fn admission_decisions_use_the_listed_pair_in_either_ledger_order() {
    for b_first in [false, true] {
        check_admission_decisions(b_first).await;
    }
}

#[cfg(test)]
async fn check_admission_decisions(b_first: bool) {
    use crate::management_auth::ManagementRecord;
    use p2panda_core::SigningKey;

    async fn call(
        server: &LocalApiServer,
        tier: LocalApiAccessTier,
        request: Request,
    ) -> ApiResult {
        let grant = server.control().authorize(tier, request)?;
        server.dispatch(grant, 1, None).await
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("node");
    let client = Arc::new(
        NativeClient::create_with_resources(
            &path,
            Ipv4Addr::LOCALHOST,
            crate::resources::ResourceConfig {
                replacement: Some(Vec::new()),
                lan_discovery: crate::resources::LanDiscovery::Disabled,
                ..Default::default()
            },
        )
        .await
        .unwrap(),
    );
    client.mark_recovery_exported().await.unwrap();
    client.acknowledge_recovery_saved().await.unwrap();
    let server = LocalApiServer::with_client(
        client.clone(),
        dir.path().to_owned(),
        LocalApiHostMode::WindowsService,
        None,
        local_frame::LeaseRegistry::new(),
    );
    let key_a = SigningKey::generate();
    let key_b = SigningKey::generate();
    let attempt = |key: &SigningKey| AdmissionRequest {
        applicant: key.verifying_key(),
        request_id: [0x0a; 16],
    };
    let (a, b) = (attempt(&key_a), attempt(&key_b));
    let pending = if b_first {
        [b.clone(), a.clone()]
    } else {
        [a.clone(), b.clone()]
    };
    let (cursor, applied) = {
        let runtime = client.runtime();
        let mut node = runtime.node.lock().await;
        node.update_device_names(|names| {
            names.set_local(&key_a, "Laptop")?;
            names.set_local(&key_b, "Laptop")
        })
        .unwrap();
        for request in &pending {
            node.store.record_admission_request(request).await.unwrap();
        }
        let next = ManagementRecord::author(
            &node.store.authorization(),
            &node.node_key,
            ManagementAction::AddMember(SigningKey::generate().verifying_key()),
            None,
        )
        .unwrap();
        node.store.ingest(&next).await.unwrap();
        (node.store.changes.cursor(), node.status().applied_count)
    };

    let Response::Requests { requests } = call(&server, ReadOnly, Request::ListRequests)
        .await
        .unwrap()
    else {
        panic!("expected the pending ledger");
    };
    assert_eq!(
        requests,
        pending.each_ref().map(|request| ServiceJoinRequestDto {
            id: "0a".repeat(16),
            applicant: request.applicant.to_string(),
            name: Some("Laptop".into()),
        })
    );
    let (row_a, row_b) = if b_first {
        (&requests[1], &requests[0])
    } else {
        (&requests[0], &requests[1])
    };
    let approve_b = Request::ApproveRequest {
        applicant: row_b.applicant.clone(),
        request_id: row_b.id.clone(),
    };
    let reject_a = Request::RejectRequest {
        applicant: row_a.applicant.clone(),
        request_id: row_a.id.clone(),
    };
    for decision in [&approve_b, &reject_a] {
        let denied = call(&server, ReadOnly, decision.clone()).await.unwrap_err();
        assert_eq!(denied.0, Code::PermissionDenied);
        for field in ["applicant", "request_id"] {
            let mut missing = serde_json::to_value(decision).unwrap();
            missing.as_object_mut().unwrap().remove(field);
            assert!(serde_json::from_value::<Request>(missing).is_err());
        }
    }
    let snapshot = client.state_snapshot().await.unwrap();
    assert_eq!(snapshot.pending_admissions, pending);
    assert_eq!(snapshot.cursor, cursor);
    assert_eq!(snapshot.status.node.applied_count, applied);
    // The record is ready: a recovering read would already have consumed it.
    assert_eq!(
        client
            .runtime()
            .node
            .lock()
            .await
            .store
            .apply_ready()
            .await
            .unwrap(),
        1
    );

    let unknown = SigningKey::generate().verifying_key().to_string();
    let other_id = "0b".repeat(16);
    for decision in [&approve_b, &reject_a] {
        for (applicant, id, expected) in [
            ("Laptop", row_a.id.as_str(), Code::InvalidArgument),
            (row_a.applicant.as_str(), "0a", Code::InvalidArgument),
            (unknown.as_str(), row_a.id.as_str(), Code::NotFound),
            (row_a.applicant.as_str(), other_id.as_str(), Code::NotFound),
        ] {
            let mut wire = serde_json::to_value(decision).unwrap();
            wire["applicant"] = applicant.into();
            wire["request_id"] = id.into();
            let request = serde_json::from_value(wire).unwrap();
            assert_eq!(
                call(&server, Operator, request).await.unwrap_err().0,
                expected
            );
            assert_eq!(client.requests().await.unwrap(), pending);
        }
    }

    assert!(matches!(
        call(&server, Operator, approve_b.clone()).await,
        Ok(Response::Ok)
    ));
    assert_eq!(client.requests().await.unwrap(), [a.clone()]);
    // A stale decision must not replay B's grant or fall through to A.
    assert_eq!(
        call(&server, Operator, approve_b).await.unwrap_err().0,
        Code::NotFound
    );
    assert!(matches!(
        call(&server, Operator, reject_a.clone()).await,
        Ok(Response::Ok)
    ));
    assert_eq!(
        call(&server, Operator, reject_a).await.unwrap_err().0,
        Code::NotFound
    );
    drop(client);
    server.shutdown().await;

    let reopened = NativeClient::open(&path, Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    assert!(reopened.requests().await.unwrap().is_empty());
    {
        let runtime = reopened.runtime();
        let mut node = runtime.node.lock().await;
        assert!(node.store.admission_rejected(&a).await.unwrap());
        assert!(node.approved_admission(&a).await.unwrap().is_none());
        assert!(!node.is_member(a.applicant));
        assert!(!node.store.admission_rejected(&b).await.unwrap());
        let grant = node.approved_admission(&b).await.unwrap().unwrap();
        assert_eq!(grant.stage, AdmissionStage::Approved);
        assert!(node.is_member(b.applicant));
        assert_eq!(node.approve_manual_admission(&b).await.unwrap(), grant);
    }
    reopened.close().await.unwrap();
}

#[cfg(test)]
#[tokio::test]
async fn diagnostic_log_merges_and_redacts_runtime_and_link_tails_within_budget() {
    let dir = tempfile::tempdir().unwrap();
    let logs_dir = dir.path().join("logs");
    fs::create_dir_all(&logs_dir).unwrap();

    fs::write(
        logs_dir.join("service-runtime-100.log"),
        concat!(
            "[ts=1 pid=100 level=INFO] SERVICE_RUNNING pipes bound\n",
            "[ts=2 pid=100 level=WARN] Authorization: Bearer super-secret-bearer-xyz\n",
            "[ts=3 pid=100 level=WARN] invite=miocube://join/INVITE-SECRET-123\n",
            "[ts=4 pid=100 level=WARN] relay https://alice:hunter2@relay.example.com:443\n",
            "[ts=5 pid=100 level=INFO] peer connected lan=192.168.1.20:41234 wan=203.0.113.42:51820\n",
        ),
    )
    .unwrap();
    fs::write(
        logs_dir.join("link-200-100.log"),
        concat!(
            "{\"event\":\"link-log-started\",\"unixMs\":200}\n",
            "{\"event\":\"relay-config\",\"auth_token\":\"relay-tok-999\"}\n",
            "{\"event\":\"precode-issued\",\"precode\":\"PRECODE-ABC\"}\n",
            "{\"event\":\"recovery_card\",\"value\":\"REC-999\"}\n",
            "{\"event\":\"member-ping\",\"lan\":\"192.168.1.20:41234\",\"wan\":\"203.0.113.42:51820\",\"wan6\":\"[2001:db8:abcd:1::9]:51820\"}\n",
        ),
    )
    .unwrap();

    let server = LocalApiServer::new_unconfigured(
        dir.path().to_owned(),
        LocalApiHostMode::WindowsService,
        None,
        crate::windows_service::leases::LeaseRegistry::new(),
    );
    super::append_log(&server.log, "ReadOnly Status ok\n".to_owned());

    let grant = server
        .control()
        .authorize(ReadOnly, Request::ExportRedactedLog { max_bytes: Some(4096) })
        .unwrap();
    let Response::RedactedLog { text } = server.dispatch(grant, 1, None).await.unwrap() else {
        panic!("expected RedactedLog response");
    };

    assert!(text.len() <= 4096);
    assert!(text.contains("ReadOnly Status ok"));
    assert!(text.contains("SERVICE_RUNNING pipes bound"));
    assert!(text.contains("link-log-started"));
    assert!(text.contains("192.168.1.20:41234"));
    assert!(text.contains("203.0.x.x:0"));
    assert!(text.contains("[2001:db8:abcd::]:0"));
    assert!(text.contains("[redacted]"));
    for forbidden in [
        "super-secret-bearer-xyz",
        "INVITE-SECRET-123",
        "hunter2",
        "relay-tok-999",
        "PRECODE-ABC",
        "REC-999",
        "203.0.113.42:51820",
        "[2001:db8:abcd:1::9]:51820",
    ] {
        assert!(
            !text.contains(forbidden),
            "diagnostic log leaked sensitive value `{forbidden}` in:\n{text}"
        );
    }

    server.shutdown().await;
}

#[cfg(test)]
#[test]
fn diagnostic_log_sanitization_drops_partial_first_line_and_caps_bytes() {
    let raw = concat!(
        "TRUNCATED_SECRET_TAIL_VALUE_DO_NOT_LEAK\n",
        "Authorization: Bearer leaked-token-777\n",
        "safe-old-line-0001\n",
        "safe-newest-line-9999\n",
    );
    let sanitized = sanitize_diagnostic_log_bytes(raw.as_bytes(), 64, true);
    assert!(sanitized.len() <= 64);
    assert!(!sanitized.contains("TRUNCATED_SECRET_TAIL_VALUE_DO_NOT_LEAK"));
    assert!(!sanitized.contains("leaked-token-777"));
    assert!(sanitized.contains("safe-newest-line-9999"));
}

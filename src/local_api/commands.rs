use std::{collections::BTreeSet, net::SocketAddr};

use iroh::{EndpointAddr, EndpointId, endpoint::UdpObservation};
use n0_watcher::Watcher as _;
use p2panda_core::{Hash, VerifyingKey};
use tokio::sync::mpsc;

use crate::{
    daily_management::ManagementAction,
    device_operation::DeviceAction,
    forwarding::{Protocol, ServeProtocol, ServeRule, ServeWhitelist},
    native_client::DeviceAlias,
    netcheck::{
        self, NatObservation, NetcheckConfig, NetcheckProbe, NetcheckSummaryCode, NetworkProbe,
        ObservedEndpoint, ProbeFuture,
    },
    service_policy::{self, Service},
    windows_service::user_protocol::format_admission_request_id,
};

use super::*;

const SERVICES: [(Service, &str); 8] = [
    (Service::Files, "files"),
    (Service::Clipboard, "clipboard"),
    (Service::TcpForward, "tcp_forward"),
    (Service::UdpForward, "udp_forward"),
    (Service::Web, "web"),
    (Service::Terminal, "terminal"),
    (Service::DesktopInput, "desktop_input"),
    (Service::DesktopStream, "desktop_stream"),
];

/// Netcheck reports evidence from the running endpoint rather than treating a
/// successful local socket bind as proof of externally reachable UDP.
struct HostProbe(Option<UdpObservation>);

impl NetcheckProbe for HostProbe {
    fn observe_nat(&self) -> ProbeFuture<'_, NatObservation> {
        Box::pin(async {
            let Some(
                observation @ UdpObservation::Fresh {
                    addresses,
                    mapping_varies_by_dest,
                    ..
                },
            ) = &self.0
            else {
                return NatObservation::default();
            };
            if !observation.is_fresh() {
                return NatObservation::default();
            }
            let observed = |address: SocketAddr| ObservedEndpoint {
                address,
                // The runtime report combines its mapping observations. It
                // does not establish a separate comparison for each family.
                mapping_varies_by_dest_ip: None,
            };
            NatObservation {
                ipv4: addresses
                    .iter()
                    .copied()
                    .find(SocketAddr::is_ipv4)
                    .map(observed),
                ipv6: addresses
                    .iter()
                    .copied()
                    .find(SocketAddr::is_ipv6)
                    .map(observed),
                mapping_varies_by_dest_ip: *mapping_varies_by_dest,
                ..Default::default()
            }
        })
    }

    fn probe_relay<'a>(&'a self, url: &'a str) -> ProbeFuture<'a, Option<Duration>> {
        static PROBE: NetworkProbe = NetworkProbe;
        PROBE.probe_relay(url)
    }
}

impl LocalApiServer {
    pub(super) async fn dispatch(
        &self,
        tier: LocalApiAccessTier,
        request: &Request,
        request_id: u64,
        events: Option<&mpsc::Sender<LocalApiEvent>>,
    ) -> ApiResult {
        authorize(tier, request)?;
        if let Some(hooks) = &self.host_hooks {
            match request {
                Request::Init { .. }
                | Request::Join { .. }
                | Request::Up
                | Request::Down
                | Request::PairStart { .. }
                | Request::PairCancel
                | Request::LeaveNetwork { .. } => {
                    let _transition = Exclusive::begin(&self.transition)?;
                    return Ok(hooks.clone().lifecycle(request).await);
                }
                Request::AcknowledgeRecoverySaved => {
                    let _transition = Exclusive::begin(&self.transition)?;
                    if let LocalApiHostNode::Running(active) = hooks.node() {
                        secrets::record_recovery_export(&active.client).await?;
                    }
                    return Ok(hooks.clone().lifecycle(request).await);
                }
                Request::BackupImport { .. }
                | Request::AdminAction {
                    action:
                        LocalApiAdminAction::ReplacementImport { .. }
                        | LocalApiAdminAction::ReplacementExport { .. },
                } => {
                    return Err(error(
                        Code::Unsupported,
                        "the host does not support importing or replacing its node through LocalAPI",
                    ));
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
                | Request::FileResume { task_id } => {
                    use LocalApiFileOperation::*;
                    let operation = match request {
                        Request::FileApprove { .. } => Approve(task_id),
                        Request::FileReject { .. } => Reject(task_id),
                        Request::FileCancel { .. } => Cancel(task_id),
                        Request::FileResume { .. } => Resume(task_id),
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
            Request::Netcheck => {
                return Ok(Response::Netcheck {
                    report: self.netcheck().await,
                });
            }
            Request::ExportRedactedLog { max_bytes } => {
                return Ok(self.diagnostic_log(*max_bytes).await);
            }
            Request::OpenStream { .. }
            | Request::StreamResize { .. }
            | Request::StreamClose { .. } => {
                return Err(invalid(
                    "stream operations require their dedicated LocalAPI connection",
                ));
            }
            Request::RecoveryCardVerify {
                card_text,
                passphrase,
            } => {
                return secrets::verify_card(card_text, passphrase.clone()).await;
            }
            Request::Init { .. }
            | Request::Join { .. }
            | Request::Up
            | Request::Down
            | Request::PairStart { .. }
            | Request::PairCancel
            | Request::SetConfig { .. }
            | Request::BackupImport { .. }
            | Request::AdminAction {
                action:
                    LocalApiAdminAction::ReplacementImport { .. }
                    | LocalApiAdminAction::ReplacementExport { .. },
            } => {
                let _transition = Exclusive::begin(&self.transition)?;
                return match request {
                    Request::Init { .. } | Request::Join { .. } => self.initialize(request).await,
                    Request::Up => self.up().await,
                    Request::Down => self.down().await,
                    Request::PairStart { alias } => self.pair_start(alias).await,
                    Request::PairCancel => self.pair_cancel().await,
                    Request::SetConfig {
                        alias,
                        operator,
                        clear_operator,
                    } => self.set_config(alias, operator, *clear_operator).await,
                    Request::BackupImport {
                        bytes_b64,
                        passphrase,
                    } => self.import_backup(bytes_b64, passphrase.clone()).await,
                    Request::AdminAction {
                        action:
                            LocalApiAdminAction::ReplacementImport {
                                bytes_b64,
                                passphrase,
                            },
                    } => self.import_backup(bytes_b64, passphrase.clone()).await,
                    Request::AdminAction {
                        action: LocalApiAdminAction::ReplacementExport { passphrase },
                    } => self.export_replacement(passphrase.clone()).await,
                    _ => unreachable!(),
                };
            }
            _ => {}
        }

        let active = self.active().await?;
        let client = &active.client;
        match request {
            Request::Peers => Ok(Response::Peers {
                peers: peers(client).await,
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
                    let reply = MemberPingDto::from(&ping);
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
                    let run = client.run_link_throughput(
                        target,
                        crate::native_link_throughput::LinkThroughputMode::Channel1,
                        |sample| {
                            if let Some(events) = events {
                                let _ = events.try_send(LocalApiEvent::ThroughputSample {
                                    request_id,
                                    peer,
                                    sample: ThroughputSampleDto::from(&sample),
                                });
                            }
                        },
                    );
                    tokio::pin!(run);
                    let result = tokio::select! {
                        biased;
                        _ = active.cancel.cancelled() => return Err(error(Code::Cancelled, "the node stopped")),
                        result = &mut run => result,
                        _ = tokio::time::sleep(Duration::from_secs(8)) => {
                            client.stop_link_throughput(target);
                            tokio::time::timeout(Duration::from_secs(5), &mut run).await
                                .map_err(|_| error(Code::TimedOut, "throughput probe did not finish"))?
                        }
                    };
                    if let Some(events) = events {
                        let _ = events.try_send(LocalApiEvent::ThroughputFinished {
                            request_id,
                            peer,
                            result: ThroughputResultDto::from(&result),
                        });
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
            } => {
                let [service] = services.as_slice() else {
                    return Err(invalid(
                        "a native guest invitation grants exactly one service",
                    ));
                };
                // The native capability does not carry an alias. It is chosen by
                // the receiving device independently of authorization.
                if alias.is_some() {
                    return Err(invalid(
                        "native guest invitations do not carry a device alias",
                    ));
                }
                let invitation = client
                    .issue_service_guest(
                        client.address(),
                        parse_service(service)?,
                        expiry(*ttl_secs)?,
                    )
                    .await
                    .map_err(failed("could not issue the guest invitation"))?;
                let expires_at_unix_ms = invitation
                    .details()
                    .map_err(|_| error(Code::Internal, "could not read the guest scope"))?
                    .expires
                    .saturating_mul(1000);
                Ok(Response::GuestInvitation {
                    invitation_text: invitation
                        .text()
                        .map_err(|_| {
                            error(Code::Internal, "could not encode the guest invitation")
                        })?
                        .into(),
                    guest_id: invitation.id().to_string(),
                    expires_at_unix_ms,
                })
            }
            Request::ListRequests => {
                // A read-only query does not invoke NativeClient::requests(),
                // which also rolls forward pending durable admission commits.
                let runtime = client.runtime();
                let node = runtime.node.lock().await;
                let requests = node
                    .store
                    .pending_admissions()
                    .await
                    .map_err(|_| error(Code::Internal, "could not read pending requests"))?;
                Ok(Response::Requests {
                    requests: requests
                        .into_iter()
                        .map(|request| ServiceJoinRequestDto {
                            applicant: request.applicant.to_string(),
                            name: node
                                .device_naming
                                .names
                                .name(request.applicant)
                                .map(str::to_owned),
                            id: format_admission_request_id(&request),
                        })
                        .collect(),
                })
            }
            Request::ApproveRequest { request_id } | Request::RejectRequest { request_id } => {
                let pending = client
                    .requests()
                    .await
                    .map_err(failed("could not read pending requests"))?;
                let entry = pending
                    .iter()
                    .find(|entry| format_admission_request_id(entry) == *request_id)
                    .ok_or_else(|| {
                        error(Code::NotFound, "no pending admission request with that ID")
                    })?;
                if matches!(request, Request::ApproveRequest { .. }) {
                    client
                        .approve(entry)
                        .await
                        .map_err(failed("could not approve the request"))?;
                } else {
                    client
                        .reject(entry)
                        .await
                        .map_err(failed("could not reject the request"))?;
                }
                Ok(Response::Ok)
            }
            Request::AclGet => acl_get(client).await,
            Request::AclSetService { service, enabled } => {
                let _update = Exclusive::begin(&self.serve_update)?;
                set_service(client, parse_service(service)?, *enabled, &self.data_dir).await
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
                entries: serve_entries(&client.serve_whitelist()),
            }),
            Request::ServeAdd {
                target,
                label,
                allowed_peers,
            } => {
                let _update = Exclusive::begin(&self.serve_update)?;
                let (protocol, target) = parse_serve_target(target)?;
                let candidates = peers(client).await;
                let mut allowed = BTreeSet::new();
                for selector in allowed_peers {
                    allowed.insert(key(resolve_peer(&candidates, selector)?)?);
                }
                let mut whitelist = client.serve_whitelist();
                let id = serve_id(protocol, target);
                let mut rule = ServeRule::new(
                    id,
                    label.clone().unwrap_or_else(|| target.to_string()),
                    target,
                    protocol,
                );
                rule.enabled = true;
                rule.allowed_peers = allowed;
                whitelist.add(rule).map_err(|err| match err {
                    crate::forwarding::ServeRuleError::DuplicateRule => {
                        error(Code::Conflict, "serve target already exists")
                    }
                    _ => invalid("invalid serve target or whitelist is full"),
                })?;
                client
                    .set_serve_whitelist(whitelist)
                    .await
                    .map_err(failed("could not add the serve target"))?;
                Ok(Response::Ok)
            }
            Request::ServeRemove { target } => {
                let _update = Exclusive::begin(&self.serve_update)?;
                let (protocol, target) = parse_serve_target(target)?;
                let rules = client.serve_whitelist();
                let id = rules
                    .rules()
                    .iter()
                    .find(|rule| rule.target == target && rule.protocol == protocol)
                    .map(|rule| rule.id.clone());
                let Some(id) = id else {
                    return Err(error(Code::NotFound, "serve target is not registered"));
                };
                let mut next = rules;
                next.remove(&id)
                    .ok_or_else(|| error(Code::NotFound, "serve target is not registered"))?;
                client
                    .set_serve_whitelist(next)
                    .await
                    .map_err(failed("could not remove the serve target"))?;
                Ok(Response::Ok)
            }
            Request::ForwardList => {
                let status = client.forwarding_status();
                let entries = status["listeners"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|listener| listener["running"] == true)
                    .map(|entry| forward_entry(entry, None))
                    .collect::<ApiResult<Vec<_>>>()?;
                Ok(Response::Forwards { entries })
            }
            Request::ForwardAddBg { .. } => {
                let (response, mut rollback) = self.prepare_background_forward(request).await?;
                rollback.disarm();
                Ok(response)
            }
            Request::ForwardRemove { id } => {
                client
                    .stop_forwarding(id)
                    .await
                    .map_err(|_| error(Code::NotFound, "forward is not active"))?;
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
            Request::FileResume { task_id } => {
                client
                    .continue_file(task_id)
                    .await
                    .map_err(failed("could not resume the file transfer"))?;
                Ok(Response::Ok)
            }
            Request::BackupExport { passphrase } => {
                secrets::export_backup(client, passphrase.clone()).await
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
            Request::AcknowledgeRecoverySaved => {
                let _transition = Exclusive::begin(&self.transition)?;
                secrets::acknowledge_recovery_saved(client).await
            }
            Request::LeaveNetwork { confirm } => leave_network(client, *confirm).await,
            Request::ReapplyAfterRemoval => {
                client
                    .new_saved_manual_attempt()
                    .await
                    .map_err(failed("could not reapply with the saved invitation"))?;
                self.start_generation(active);
                Ok(Response::Ok)
            }
            Request::AdminAction { action } => admin(client, action).await,
            Request::Ping { .. }
            | Request::Status
            | Request::Netcheck
            | Request::ExportRedactedLog { .. }
            | Request::OpenStream { .. }
            | Request::StreamResize { .. }
            | Request::StreamClose { .. }
            | Request::RecoveryCardVerify { .. }
            | Request::Init { .. }
            | Request::Join { .. }
            | Request::Up
            | Request::Down
            | Request::PairStart { .. }
            | Request::PairCancel
            | Request::SetConfig { .. }
            | Request::BackupImport { .. } => {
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
        let (bind, target, protocol) = forward_args(bind_addr, target, protocol)?;
        let result = start_forward(&active.client, peer, bind, target, protocol).await?;
        let rollback = streams::NativeStream::forward(active.client, native_id(&result)?);
        Ok((
            Response::ForwardAdded {
                entry: forward_entry(&result, Some(peer))?,
            },
            rollback,
        ))
    }

    async fn netcheck(&self) -> LocalApiNetcheckDto {
        let (config, observation) = match self.active().await {
            Ok(active) => {
                let runtime = active.client.runtime();
                let config = runtime.node.lock().await.resource_configuration().ok();
                let observation = runtime.resources.endpoint().udp_observation().get();
                (config, Some(observation))
            }
            Err(_) => (None, None),
        };
        let report = netcheck::run_netcheck(NetcheckConfig {
            relay_urls: config
                .and_then(|config| {
                    config
                        .relay_map(crate::resources::ResourceUse::DataRelay)
                        .ok()
                })
                .map(|relays| {
                    relays
                        .urls::<Vec<_>>()
                        .into_iter()
                        .map(|url| url.to_string())
                        .collect()
                })
                .unwrap_or_default(),
            probe: Arc::new(HostProbe(observation)),
            ..Default::default()
        })
        .await;
        fn endpoint_dto(value: ObservedEndpoint) -> LocalApiObservedEndpointDto {
            LocalApiObservedEndpointDto {
                address: value.address,
                mapping_varies_by_dest_ip: value.mapping_varies_by_dest_ip,
            }
        }
        LocalApiNetcheckDto {
            captured_at_unix_ms: report.captured_at_unix_ms,
            udp_available: report.udp_available,
            local_ipv4: report.local_ipv4,
            local_ipv6: report.local_ipv6,
            ipv4: report.ipv4.map(endpoint_dto),
            ipv6: report.ipv6.map(endpoint_dto),
            mapping_varies_by_dest_ip: report.mapping_varies_by_dest_ip,
            hairpinning: report.hairpinning,
            upnp: report.port_mapping.upnp,
            nat_pmp: report.port_mapping.nat_pmp,
            pcp: report.port_mapping.pcp,
            preferred_relay: report.preferred_relay,
            relays: report
                .relays
                .into_iter()
                .map(|relay| LocalApiRelayLatencyDto {
                    name: relay.name,
                    url: relay.url,
                    rtt_ms: relay.rtt_ms,
                    reachable: relay.reachable,
                    preferred: relay.preferred,
                })
                .collect(),
            captive_portal_suspected: report.captive_portal_suspected,
            summary_zh: report.summary_zh,
            summary_code: match report.summary_code {
                NetcheckSummaryCode::DirectReady => LocalApiNetcheckSummary::DirectReady,
                NetcheckSummaryCode::SymmetricNatRelayFallback => {
                    LocalApiNetcheckSummary::SymmetricNatRelayFallback
                }
                NetcheckSummaryCode::RelayOnly => LocalApiNetcheckSummary::RelayOnly,
                NetcheckSummaryCode::UdpRestricted => LocalApiNetcheckSummary::UdpRestricted,
                NetcheckSummaryCode::Offline => LocalApiNetcheckSummary::Offline,
            },
            diagnostics_redacted: report.diagnostics_redacted,
        }
    }

    async fn diagnostic_log(&self, max_bytes: Option<usize>) -> Response {
        let log = self
            .log
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let limit = max_bytes.unwrap_or(4096);
        let mut used = 0usize;
        let lines: Vec<_> = log
            .iter()
            .rev()
            .take_while(|line| {
                used += line.len();
                used <= limit
            })
            .collect();
        Response::RedactedLog {
            text: lines.into_iter().rev().map(String::as_str).collect(),
        }
    }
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

async fn peers(client: &NativeClient) -> Vec<LocalApiPeerDto> {
    let status = client.status().await;
    let links = client.member_links().await;
    let online: BTreeSet<_> = links
        .peers
        .iter()
        .filter(|link| link.session.is_some())
        .map(|link| NodeId::from_bytes(*link.peer.as_bytes()))
        .collect();
    let runtime = client.runtime();
    let declarations = {
        let node = runtime.node.lock().await;
        let services = runtime.services.lock().await;
        services
            .access_shared(&node)
            .ok()
            .map(|access| access.ledger.declarations())
            .unwrap_or_default()
    };
    status
        .node
        .members
        .into_iter()
        .filter(|(id, _)| *id != status.node.node_id)
        .map(|(id, access)| {
            let node_id = NodeId::from_bytes(*id.as_bytes());
            LocalApiPeerDto {
                node_id,
                alias: status.member_display_names.get(&id).cloned(),
                role: if access.is_manage() {
                    MemberRoleDto::Administrator
                } else {
                    MemberRoleDto::Member
                },
                online: online.contains(&node_id),
                active_services: declarations
                    .iter()
                    .filter(|d| d.provider == id && d.capable && d.enabled)
                    .map(|d| service_name(d.service).to_owned())
                    .collect(),
            }
        })
        .collect()
}

pub(super) async fn resolve(client: &NativeClient, selector: &str) -> ApiResult<NodeId> {
    resolve_peer(&peers(client).await, selector)
}

pub(super) fn resolve_peer(peers: &[LocalApiPeerDto], selector: &str) -> ApiResult<NodeId> {
    let selector = selector.trim();
    if selector.is_empty() {
        return Err(invalid("peer must not be empty"));
    }
    if let Ok(exact) = selector.to_ascii_lowercase().parse::<NodeId>()
        && peers.iter().any(|peer| peer.node_id == exact)
    {
        return Ok(exact);
    }
    let id_prefix = selector.to_ascii_lowercase();
    let matching_ids = peers.iter().filter(|peer| {
        peer.node_id.to_string().starts_with(&id_prefix)
            || endpoint(peer.node_id)
                .is_ok_and(|id| id.to_string().to_ascii_lowercase().starts_with(&id_prefix))
    });
    let alias_prefix = selector.to_lowercase();
    let matching_aliases = peers.iter().filter(|peer| {
        peer.alias
            .as_ref()
            .is_some_and(|alias| alias.to_lowercase().starts_with(&alias_prefix))
    });
    let ids: BTreeSet<_> = matching_ids
        .chain(matching_aliases)
        .map(|peer| peer.node_id)
        .collect();
    match ids.len() {
        0 => Err(error(Code::PeerNotFound, "no peer matches the selector")),
        1 => Ok(*ids.first().expect("one matching peer")),
        _ => Err(error(
            Code::AmbiguousPeer,
            format!(
                "ambiguous peer; candidates: {}",
                ids.iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        )),
    }
}

fn service_name(service: Service) -> &'static str {
    SERVICES
        .iter()
        .find(|(kind, _)| *kind == service)
        .expect("all native service names")
        .1
}

fn parse_service(name: &str) -> ApiResult<Service> {
    SERVICES
        .iter()
        .find_map(|&(service, wire)| (name == wire).then_some(service))
        .ok_or_else(|| invalid("unknown service"))
}

pub(super) async fn active_services(client: &NativeClient) -> Vec<String> {
    local_service_switches(client)
        .await
        .into_iter()
        .filter(|(_, enabled)| *enabled)
        .map(|(service, _)| service.to_owned())
        .collect()
}

async fn local_service_switches(client: &NativeClient) -> Vec<(String, bool)> {
    let Ok(status) = client.service_status().await else {
        return Vec::new();
    };
    let mut switches: Vec<_> = status["services"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let service = parse_service(row["service"].as_str()?).ok()?;
            Some((service_name(service).to_owned(), row["enabled"].as_bool()?))
        })
        .collect();
    switches.push((
        "desktop_stream".to_owned(),
        client.desktop_stream_status().enabled,
    ));
    switches
}

async fn acl_get(client: &NativeClient) -> ApiResult {
    let switches = local_service_switches(client).await;
    let runtime = client.runtime();
    let node = runtime.node.lock().await;
    let services = runtime.services.lock().await;
    let access = services
        .access_shared(&node)
        .map_err(failed("could not read the service ACL"))?;
    let services = SERVICES
        .into_iter()
        .map(|(service, name)| {
            let rule = access.ledger.rule(access.local, service).rule;
            let peer_rules = rule
                .allowed
                .into_iter()
                .map(|peer| (NodeId::from_bytes(*peer.as_bytes()), true))
                .chain(
                    rule.denied
                        .into_iter()
                        .map(|peer| (NodeId::from_bytes(*peer.as_bytes()), false)),
                )
                .collect();
            LocalApiServiceAclDto {
                service: name.to_owned(),
                enabled: switches
                    .iter()
                    .any(|(service, enabled)| service == name && *enabled),
                peer_rules,
            }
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
    let runtime = client.runtime();
    let current = {
        let node = runtime.node.lock().await;
        let services = runtime.services.lock().await;
        let access = services
            .access_shared(&node)
            .map_err(failed("could not read the service ACL"))?;
        access.ledger.rule(access.local, service)
    };
    let mut rule = current.rule;
    if allowed {
        rule.denied.remove(&peer);
        rule.allowed.insert(peer);
    } else {
        rule.allowed.remove(&peer);
        rule.denied.insert(peer);
    }
    client
        .set_service_rule(current.provider, service, current.revision, rule)
        .await
        .map_err(failed("could not update the peer ACL"))?;
    Ok(Response::Ok)
}

async fn set_service(
    client: &NativeClient,
    service: Service,
    enabled: bool,
    data_dir: &Path,
) -> ApiResult {
    let switches = local_service_switches(client).await;
    if switches
        .iter()
        .any(|(name, current)| name == service_name(service) && enabled == *current)
    {
        return Ok(Response::Ok);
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
        }
        (Service::Clipboard, false) => client
            .disable_clipboard()
            .await
            .map_err(failed("could not disable clipboard access"))?,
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
        (Service::DesktopInput, enabled) => client
            .set_desktop_input_enabled(enabled)
            .await
            .map_err(failed("could not change desktop input access"))?,
        (Service::DesktopStream, false) => client
            .set_desktop_stream_host_enabled(false, None)
            .await
            .map_err(failed("could not disable desktop sharing"))?,
        (Service::TcpForward | Service::UdpForward, _) => {
            let protocol = if service == Service::TcpForward {
                ServeProtocol::Tcp
            } else {
                ServeProtocol::Udp
            };
            let mut list = client.serve_whitelist();
            let ids: Vec<_> = list
                .rules()
                .iter()
                .filter(|rule| rule.protocol == protocol)
                .map(|rule| rule.id.clone())
                .collect();
            if enabled && ids.is_empty() {
                return Err(invalid("add a serve target before enabling forwarding"));
            }
            for id in ids {
                list.set_enabled(&id, enabled)
                    .map_err(|_| invalid("invalid serve target"))?;
            }
            client
                .set_serve_whitelist(list)
                .await
                .map_err(failed("could not change the forwarding service"))?;
        }
        _ => {
            return Err(error(
                Code::Unsupported,
                "this provider requires host-specific setup",
            ));
        }
    }
    Ok(Response::Ok)
}

fn parse_serve_target(value: &str) -> ApiResult<(ServeProtocol, SocketAddr)> {
    let (protocol, target) = match value.split_once("://") {
        None => (ServeProtocol::Tcp, value),
        Some(("tcp", target)) => (ServeProtocol::Tcp, target),
        Some(("udp", target)) => (ServeProtocol::Udp, target),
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

fn serve_id(protocol: ServeProtocol, target: SocketAddr) -> String {
    format!("{protocol:?}/{target}")
}

fn serve_entries(whitelist: &ServeWhitelist) -> Vec<LocalApiServeEntryDto> {
    whitelist
        .rules()
        .iter()
        .map(|rule| {
            let target = match rule.protocol {
                ServeProtocol::Tcp => rule.target.to_string(),
                ServeProtocol::Udp => format!("udp://{}", rule.target),
                ServeProtocol::WebTcp => format!("web://{}", rule.target),
            };
            LocalApiServeEntryDto {
                label: (rule.name != rule.target.to_string()).then(|| rule.name.clone()),
                target,
                allowed_peers: rule
                    .allowed_peers
                    .iter()
                    .map(|key| NodeId::from_bytes(*key.as_bytes()))
                    .collect(),
            }
        })
        .collect()
}

pub(super) fn forward_args(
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

pub(super) async fn start_forward(
    client: &NativeClient,
    peer: NodeId,
    bind: SocketAddr,
    target: SocketAddr,
    protocol: Protocol,
) -> ApiResult<serde_json::Value> {
    client
        .start_forwarding(EndpointAddr::new(endpoint(peer)?), protocol, target, bind)
        .await
        .map_err(|_| {
            error(
                Code::Conflict,
                "could not bind the listener or forwarding access was denied",
            )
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
    })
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

pub(crate) async fn leave_network(client: &NativeClient, confirm: bool) -> ApiResult {
    require_confirmation(confirm, "confirm leaving the network")?;
    if client
        .guest_status()
        .await
        .map_err(failed("could not check node role"))?
        .is_some()
    {
        client
            .end_guest()
            .await
            .map_err(failed("could not end the guest session"))?;
        return Ok(Response::Ok);
    }
    device_action(
        client,
        DeviceAction::Leave,
        key(NodeId::from_bytes(*client.address().id.as_bytes()))?,
    )
    .await
}

async fn device_action(
    client: &NativeClient,
    action: DeviceAction,
    target: VerifyingKey,
) -> ApiResult {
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
        client.confirm_device_operation(id).await.map_err(failed(
            "could not confirm the operation with the held genesis credential",
        ))?;
    } else {
        client
            .execute_device_operation(id)
            .await
            .map_err(failed("could not apply the device operation"))?;
    }
    Ok(Response::Ok)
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

async fn admin(client: &NativeClient, action: &LocalApiAdminAction) -> ApiResult {
    let result = match action {
        LocalApiAdminAction::RoleSet { peer, role } => {
            let peer = key(resolve(client, peer).await?)?;
            let action = match role {
                MemberRoleDto::Administrator => DeviceAction::AppointAdministrator,
                MemberRoleDto::Member => DeviceAction::DemoteAdministrator,
            };
            return device_action(client, action, peer).await;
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
        LocalApiAdminAction::RotationStatus => {
            let progress = client
                .rotation_progress()
                .await
                .map_err(|_| error(Code::Internal, "could not read rotation progress"))?;
            LocalApiAdminResult::RotationStatus {
                stage: progress
                    .as_ref()
                    .map(|p| format!("{:?}", p.stage).to_lowercase()),
                pending_peers: progress
                    .into_iter()
                    .flat_map(|p| {
                        let acknowledged = p.acknowledged;
                        p.retained
                            .into_iter()
                            .filter(move |peer| !acknowledged.contains(peer))
                            .map(|peer| VerifyingKeyId::from_bytes(*peer.as_bytes()))
                    })
                    .collect(),
            }
        }
        LocalApiAdminAction::RotationTrigger => {
            client
                .begin_admission_rotation(None)
                .await
                .map_err(failed("could not start admission-secret rotation"))?;
            return Ok(Response::Ok);
        }
        LocalApiAdminAction::MigrationStatus => {
            let migration = client.migration_progress();
            LocalApiAdminResult::MigrationStatus {
                stage: migration
                    .as_ref()
                    .and_then(|p| serde_json::to_value(p.phase).ok())
                    .and_then(|v| v.as_str().map(str::to_owned)),
                destination: migration.map(|p| network_id(p.destination)),
            }
        }
        LocalApiAdminAction::ReplacementExport { .. }
        | LocalApiAdminAction::ReplacementImport { .. } => {
            unreachable!("replacement needs exclusive lifecycle ownership")
        }
    };
    Ok(Response::AdminAction { result })
}

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use tokio::{
    io::{DuplexStream, duplex},
    task::JoinHandle,
};
use zeroize::{Zeroize, Zeroizing};

use super::*;
use crate::local_frame::LeaseRegistry;

// Each sample is the only file left in an otherwise empty data directory.
pub(crate) const DAMAGED_FLAT_STATE: &[&str] = &[
    "replacement.restore",
    "node.key",
    "genesis.credential",
    "network.anchor",
];

#[track_caller]
pub(crate) fn assert_damaged_state_unchanged(data: &Path, marker: &str) {
    assert!(!data.join("node").try_exists().unwrap(), "{marker}");
    assert_eq!(
        data.join("node.key").try_exists().unwrap(),
        marker == "node.key"
    );
    assert_eq!(fs::read(data.join(marker)).unwrap(), b"corrupt");
}

pub(crate) async fn join_invitation() -> crate::native_client::ClientInvitation {
    let tmp = tempfile::tempdir().unwrap();
    let node = crate::native_network::NativeNetwork::create(tmp.path().join("issuer"))
        .await
        .unwrap();
    let invitation = node.manual_invitation().unwrap();
    node.close().await;
    crate::native_client::ClientInvitation::new(
        invitation.encode(),
        iroh::EndpointAddr::new(invitation.contact),
        None,
        Default::default(),
    )
    .unwrap()
}

#[tokio::test]
async fn portable_invitation_is_the_join_credential_not_a_launcher_alias() {
    let invitation = join_invitation().await;
    let text = invitation.text().unwrap();
    let join = |text: String, precode| Request::Join {
        credential: text.into(),
        precode,
        alias: None,
    };
    let parsed = LocalApiInitialization::parse(&join(text.clone(), false)).unwrap();
    assert_eq!(
        parsed.invitation.unwrap().encode().unwrap(),
        invitation.encode().unwrap()
    );
    assert!(LocalApiInitialization::parse(&join(text.clone(), true)).is_err());
    let launcher = text.replacen("miocube://", "miocube-onboarding://", 1);
    assert!(LocalApiInitialization::parse(&join(launcher, false)).is_err());
}

pub(crate) async fn onboarding_requests() -> [Request; 2] {
    [
        Request::Init {
            alias: Some("daemon".to_owned()),
        },
        Request::Join {
            credential: join_invitation().await.text().unwrap().into(),
            precode: false,
            alias: Some("daemon".to_owned()),
        },
    ]
}

#[tokio::test]
async fn local_api_refuses_onboarding_over_damaged_flat_state() {
    let requests = onboarding_requests().await;
    for &marker in DAMAGED_FLAT_STATE {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path();
        let server = LocalApiServer::unconfigured(
            data.to_owned(),
            LocalApiHostMode::WindowsService,
            None,
            LeaseRegistry::new(),
        );
        fs::write(data.join(marker), b"corrupt").unwrap();
        for request in requests
            .clone()
            .into_iter()
            .chain([Request::PairStart { alias: None }])
        {
            assert!(
                matches!(
                    server.handle_request(&context(Admin), request).await,
                    Response::Error {
                        code: Code::Conflict,
                        ..
                    }
                ),
                "{marker}"
            );
        }
        assert!(matches!(
            server.handle_request(&context(Admin), Request::Up).await,
            Response::Error {
                code: Code::Internal,
                ..
            }
        ));
        assert_damaged_state_unchanged(data, marker);
        server.shutdown().await;
    }
}

#[tokio::test]
async fn local_api_reports_node_inspection_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path();
    let server = LocalApiServer::unconfigured(
        data.to_owned(),
        LocalApiHostMode::WindowsService,
        None,
        LeaseRegistry::new(),
    );
    fs::write(data.join("network.anchor"), b"partial").unwrap();
    fs::write(data.join("node"), b"not a directory").unwrap();
    for request in [Request::Init { alias: None }, Request::Up] {
        assert!(matches!(
            server.handle_request(&context(Admin), request).await,
            Response::Error {
                code: Code::Internal,
                ..
            }
        ));
    }
    assert!(matches!(server.state.read().await.node, Node::Unconfigured));
    server.shutdown().await;
}

pub(crate) fn context(tier: LocalApiAccessTier) -> LocalApiConnectionContext {
    LocalApiConnectionContext {
        tier,
        caller_id: "local-test-caller".to_owned(),
        transport_label: "duplex".to_owned(),
    }
}

pub(crate) fn connect(
    server: Arc<LocalApiServer>,
    authenticate: impl FnMut(&DuplexStream) -> Result<LocalApiConnectionContext, IpcError>
    + Send
    + 'static,
) -> (DuplexStream, JoinHandle<Result<(), IpcError>>) {
    let (client, pipe) = duplex(128 * 1024);
    let task = tokio::spawn(async move {
        server
            .serve_stream(pipe, authenticate, CancellationToken::new())
            .await
    });
    (client, task)
}

async fn finish(task: JoinHandle<Result<(), IpcError>>) {
    tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[derive(Default)]
struct RecordingHost {
    calls: Mutex<Vec<&'static str>>,
    down: AtomicBool,
}

impl LocalApiHostHooks for RecordingHost {
    fn node(&self) -> LocalApiHostNode {
        LocalApiHostNode::Inactive(if self.down.load(Ordering::Relaxed) {
            Stage::Down
        } else {
            Stage::Unconfigured
        })
    }

    fn lifecycle(self: Arc<Self>, request: &LocalApiRequest) -> LocalApiHostFuture<'_> {
        Box::pin(async move {
            let call = match request {
                Request::Init { .. } => "init",
                Request::PairStart { .. } => "pair",
                Request::PairCurrent => {
                    self.calls.lock().unwrap().push("pair_current");
                    return Response::CurrentPairing { pairing_text: None };
                }
                Request::RecordRecoveryCardDelivery { .. } => "delivery",
                Request::AcknowledgeRecoverySaved => "acknowledge",
                Request::Join { .. } => "join",
                Request::Up => {
                    self.down.store(false, Ordering::Relaxed);
                    "up"
                }
                Request::Down => {
                    self.down.store(true, Ordering::Relaxed);
                    "down"
                }
                Request::LeaveNetwork { confirm: true } => "leave",
                _ => panic!("unexpected lifecycle request: {request:?}"),
            };
            self.calls.lock().unwrap().push(call);
            Response::Ok
        })
    }

    fn set_service(
        &self,
        service: crate::service_policy::Service,
        enabled: bool,
    ) -> LocalApiHostFuture<'_> {
        Box::pin(async move {
            assert_eq!(service, crate::service_policy::Service::Clipboard);
            assert!(enabled);
            self.calls.lock().unwrap().push("clipboard");
            Response::Ok
        })
    }

    fn files<'a>(&'a self, operation: LocalApiFileOperation<'a>) -> LocalApiHostFuture<'a> {
        Box::pin(async move {
            assert!(matches!(
                operation,
                LocalApiFileOperation::Approve("incoming")
            ));
            self.calls.lock().unwrap().push("approve");
            error(Code::NoInteractiveCompanion, "companion detached").into()
        })
    }
}

#[tokio::test]
async fn hosted_requests_delegate_after_authorization_and_use_the_live_host_stage() {
    let profile = tempfile::tempdir().unwrap();
    let host = Arc::new(RecordingHost::default());
    let server = Arc::new(
        LocalApiServer::unconfigured(
            profile.path().to_owned(),
            LocalApiHostMode::WindowsService,
            None,
            LeaseRegistry::new(),
        )
        .with_host_hooks(host.clone()),
    );
    server.set_operator(Some(OPERATOR_SID)).await.unwrap();
    let clipboard = || Request::AclSetService {
        service: "clipboard".to_owned(),
        enabled: true,
    };
    assert!(matches!(
        server.handle_request(&context(ReadOnly), clipboard()).await,
        Response::Error {
            code: Code::PermissionDenied,
            ..
        }
    ));
    let delivery = Request::RecordRecoveryCardDelivery {
        origin: RecoveryExportOrigin([7; 16]),
    };
    for request in [
        Request::PairStart { alias: None },
        Request::PairCurrent,
        delivery.clone(),
        Request::AcknowledgeRecoverySaved,
    ] {
        assert!(matches!(
            server
                .handle_request(&windows_operator_context(), request)
                .await,
            Response::Error {
                code: Code::PermissionDenied,
                ..
            },
        ));
    }
    assert!(host.calls.lock().unwrap().is_empty());

    let (mut client, task) = connect(server.clone(), |_| Ok(context(Admin)));
    for request in [
        clipboard(),
        Request::Init { alias: None },
        Request::PairStart { alias: None },
        delivery,
        Request::AcknowledgeRecoverySaved,
        Request::Join {
            credential: "handled by the host".to_owned().into(),
            precode: false,
            alias: None,
        },
        Request::LeaveNetwork { confirm: true },
        Request::Down,
    ] {
        assert!(matches!(
            connect_and_call(&mut client, request).await.unwrap(),
            Response::Ok
        ));
    }
    {
        let _transition = Exclusive::begin(&server.transition).unwrap();
        assert!(matches!(
            connect_and_call(&mut client, Request::PairCurrent)
                .await
                .unwrap(),
            Response::CurrentPairing { pairing_text: None }
        ));
    }
    let suspended = status(&mut client, Stage::Down).await;
    assert_eq!(
        suspended.configuration_identity().unwrap(),
        LocalApiNodeIdentity::RequiresOfflineRead
    );
    assert!(matches!(
        connect_and_call(&mut client, Request::Up).await.unwrap(),
        Response::Ok
    ));
    status(&mut client, Stage::Unconfigured).await;

    assert!(matches!(
        connect_and_call(
            &mut client,
            Request::FileApprove {
                task_id: "incoming".to_owned()
            }
        )
        .await
        .unwrap(),
        Response::Error {
            code: Code::NoInteractiveCompanion,
            ..
        }
    ));
    drop(client);
    finish(task).await;
    server.shutdown().await;
    assert_eq!(
        host.calls.lock().unwrap().as_slice(),
        &[
            "clipboard",
            "init",
            "pair",
            "delivery",
            "acknowledge",
            "join",
            "leave",
            "down",
            "pair_current",
            "up",
            "approve"
        ],
    );
    assert!(!profile.path().join("node").exists());
}

#[test]
fn virtual_network_privileges_follow_the_command_and_its_target() {
    use UserControlRequest as U;
    use miocube_types::virtual_network::VirtualNetworkSelectorDto;
    let local = VerifyingKeyId::from_bytes([1; 32]);
    let remote = VerifyingKeyId::from_bytes([2; 32]);
    let own = DigestId::from_bytes([3; 32]);
    let other = DigestId::from_bytes([4; 32]);
    let selector = VirtualNetworkSelectorDto {
        proto: None,
        port_start: None,
        port_end: None,
    };
    let mut cases = vec![
        (U::VirtualNetworkStatus, ReadOnly),
        (
            U::SubnetConflicts {
                query: miocube_types::virtual_network::SubnetConflictQuery {
                    revision: own,
                    route_id: "office".into(),
                    mode: miocube_types::virtual_network::SubnetAcceptMode::BareIpv4,
                    reason: miocube_types::virtual_network::SubnetRouteBlockReason::RemoteOverlap,
                    offset: 0,
                },
            },
            ReadOnly,
        ),
        (
            U::SetVirtualNetworkPool {
                ipv4_cidr: "100.64.0.0/10".into(),
                ula_prefix: None,
            },
            Admin,
        ),
        (
            U::ApproveSubnetRoute {
                offer_id: other,
                approve_as_backup_for: None,
                priority: None,
            },
            Admin,
        ),
        (U::RevokeSubnetRoute { offer_id: own }, Admin),
        (U::WithdrawSubnetRoute { offer_id: own }, Operator),
        (U::WithdrawSubnetRoute { offer_id: other }, Admin),
        (
            U::AdvertiseSubnetRoute {
                prefix: "192.168.10.0/24".into(),
                route_id: None,
                backup_for_route_id: None,
                label: None,
            },
            Operator,
        ),
        (
            U::ClaimVirtualIp {
                ipv4: None,
                ipv6: None,
            },
            Operator,
        ),
    ];
    for enabled in [false, true] {
        cases.push((U::SetVirtualNetworkEnabled { enabled }, Operator));
        cases.push((
            U::AcceptSubnetRoute {
                route_id: "lan".into(),
                enabled,
                via6: false,
                preferred_provider: None,
            },
            Operator,
        ));
    }
    for provider in [None, Some(local), Some(remote)] {
        let writer = if provider == Some(remote) {
            Admin
        } else {
            Operator
        };
        cases.push((U::VirtualNetworkAcl { provider }, ReadOnly));
        cases.push((
            U::SetVirtualIpRule {
                provider,
                peer: remote,
                selector: selector.clone(),
                effect: None,
            },
            writer,
        ));
        cases.push((
            U::SetSubnetRule {
                provider,
                route_id: "lan".into(),
                peer: remote,
                sub_prefix: None,
                selector: selector.clone(),
                effect: None,
            },
            writer,
        ));
    }
    for (command, required) in cases {
        let request: Request =
            serde_json::from_value(serde_json::to_value(&command).unwrap()).unwrap();
        for tier in [ReadOnly, Operator, Admin] {
            let allowed =
                tier == Admin || required == ReadOnly || (tier == Operator && required == Operator);
            let target =
                || {
                    commands::authorize_virtual_network_target(tier, &command, local, |id| {
                        Ok(id == own)
                    })
                };
            assert_eq!(
                crate::windows_service::user_bridge::permits_control_request(tier, &command)
                    && target().is_ok(),
                allowed,
                "Conn #1 {tier:?} {command:?}"
            );
            for host in [
                LocalApiHostMode::UnixDaemon,
                LocalApiHostMode::WindowsService,
            ] {
                let result = LocalControl { host }
                    .authorize(tier, request.clone())
                    .and_then(|_| target());
                assert_eq!(
                    result.err().map(|failure| failure.0),
                    (!allowed).then_some(Code::PermissionDenied),
                    "{host:?} {tier:?} {command:?}"
                );
            }
        }
    }
}

#[cfg(not(target_os = "android"))]
#[tokio::test]
async fn virtual_network_advertise_rejects_non_physical_prefix_as_invalid_argument() {
    use crate::virtual_network::tun::{InMemoryTun, PhysicalSubnetInfo, TunConfig};

    let data = tempfile::tempdir().unwrap();
    let client = NativeClient::create(&data.path().join("node"), "0.0.0.0".parse().unwrap())
        .await
        .unwrap();
    let (tun, inventory) = InMemoryTun::new(TunConfig::default());
    inventory
        .set_physical_subnets(vec![PhysicalSubnetInfo {
            cidr: "192.168.63.0/24".parse().unwrap(),
            interface_name: "test-lan".into(),
            interface_index: 42,
            on_link: true,
            metric: 10,
            local_ip: "192.168.63.2".parse().unwrap(),
        }])
        .unwrap();
    client
        .install_test_virtual_network_tun(Arc::new(tun), false)
        .await;
    client.set_virtual_network_enabled(true).await.unwrap();

    let request = UserControlRequest::AdvertiseSubnetRoute {
        prefix: "172.20.40.0/24".into(),
        route_id: None,
        backup_for_route_id: None,
        label: None,
    };
    let err = call_virtual_network(&client, Operator, request)
        .await
        .unwrap_err();
    assert!(matches!(
        Response::from(err),
        Response::Error { code: Code::InvalidArgument, message }
            if message == "the requested subnet is not covered by an advertisable local physical LAN"
    ));
    assert!(client.virtual_network_status().await.routes.is_empty());
    client.close().await.unwrap();
}

const OPERATOR_SID: &str = "S-1-5-21-1-2-3-1001";

fn windows_operator_context() -> LocalApiConnectionContext {
    LocalApiConnectionContext {
        caller_id: OPERATOR_SID.into(),
        ..context(Operator)
    }
}

#[tokio::test]
async fn pipe_classification_and_status_share_one_live_policy_per_request() {
    struct Policy(AtomicUsize);
    impl OperatorIdentity for Policy {
        fn live_operator(&self, _: &Path) -> Option<String> {
            (self.0.fetch_add(1, Ordering::SeqCst) == 0).then(|| OPERATOR_SID.to_owned())
        }

        fn is_current_operator(&self, _: &Path, _: &str) -> bool {
            panic!("pipe admission must not reopen the operator policy")
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let mut server = LocalApiServer::unconfigured(
        dir.path().into(),
        LocalApiHostMode::WindowsService,
        None,
        LeaseRegistry::new(),
    );
    let policy = Arc::new(Policy(AtomicUsize::new(0)));
    server.identity = Some(policy.clone());
    let (mut client, pipe) = duplex(4096);
    let task = tokio::spawn(async move {
        server
            .serve_authenticated_stream(
                pipe,
                |_, sid| {
                    assert!(sid.is_none_or(|value| value == OPERATOR_SID));
                    // Even a listener retaining its first classification must
                    // lose Operator after the policy is cleared.
                    Ok(windows_operator_context())
                },
                CancellationToken::new(),
                None,
            )
            .await
    });
    for (count, tier, sid) in [(1, Operator, Some(OPERATOR_SID)), (2, ReadOnly, None)] {
        let Response::Status { snapshot } = connect_and_call(&mut client, Request::Status)
            .await
            .unwrap()
        else {
            panic!("expected status")
        };
        assert_eq!(snapshot.access_tier, tier);
        assert_eq!(snapshot.operator.as_deref(), sid);
        assert_eq!(policy.0.load(Ordering::SeqCst), count);
    }
    drop(client);
    finish(task).await;
}

#[tokio::test]
async fn windows_operator_changes_apply_live_and_admin_can_repair_invalid_records() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg =
        crate::windows_service::ServiceConfig::new(None, Some(dir.path().into())).unwrap();
    cfg.operator_sid = Some(OPERATOR_SID.into());
    std::fs::write(cfg.settings_path(), serde_json::to_vec(&cfg).unwrap()).unwrap();
    let server = LocalApiServer::new_unconfigured(
        dir.path().into(),
        LocalApiHostMode::WindowsService,
        None,
        crate::windows_service::LeaseRegistry::new(),
    );
    let first = windows_operator_context();
    let second = LocalApiConnectionContext {
        caller_id: "S-1-5-21-1-2-3-1002".into(),
        ..context(Operator)
    };
    let set_operator = |operator: &str| {
        Request::SetConfig(ConfigEdit::SetOperator {
            operator: operator.to_owned(),
        })
    };
    assert_eq!(server.effective_tier(&first).await, Operator);
    cfg.operator_sid = Some(second.caller_id.clone());
    std::fs::write(cfg.settings_path(), serde_json::to_vec(&cfg).unwrap()).unwrap();
    assert_eq!(server.effective_tier(&first).await, ReadOnly);
    assert_eq!(server.effective_tier(&second).await, Operator);
    cfg.operator_sid = Some(OPERATOR_SID.into());
    std::fs::write(cfg.settings_path(), serde_json::to_vec(&cfg).unwrap()).unwrap();
    assert!(matches!(
        server
            .handle_request(&context(Admin), set_operator(&second.caller_id))
            .await,
        Response::Ok
    ));
    assert_eq!(server.effective_tier(&first).await, ReadOnly);
    assert_eq!(server.effective_tier(&second).await, Operator);
    let clear = Request::SetConfig(ConfigEdit::ClearOperator {});
    assert!(matches!(
        server.handle_request(&context(Admin), clear).await,
        Response::Ok
    ));
    assert_eq!(server.effective_tier(&first).await, ReadOnly);
    assert_eq!(server.effective_tier(&second).await, ReadOnly);
    let record = dir.path().join(OPERATOR_SETTINGS);
    std::fs::write(&record, b"{").unwrap();
    assert_eq!(server.effective_tier(&first).await, ReadOnly);
    assert_eq!(server.effective_tier(&context(Admin)).await, Admin);
    std::fs::remove_file(record).unwrap();
    std::fs::write(cfg.settings_path(), b"{").unwrap();
    assert_eq!(server.effective_tier(&first).await, ReadOnly);
    assert!(matches!(
        server
            .handle_request(&context(Admin), set_operator(OPERATOR_SID))
            .await,
        Response::Ok
    ));
    assert_eq!(server.effective_tier(&first).await, Operator);
}

#[tokio::test]
async fn per_request_authentication_and_privilege_boundaries() {
    let profile = tempfile::tempdir().unwrap();
    let server = Arc::new(LocalApiServer::unconfigured(
        profile.path().to_owned(),
        LocalApiHostMode::Standalone,
        None,
        LeaseRegistry::new(),
    ));
    const READS: &[&str] = &[
        r#"{"op":"ping","seq":7}"#,
        r#"{"op":"status"}"#,
        r#"{"op":"peers"}"#,
        r#"{"op":"subnet_routes"}"#,
        r#"{"op":"virtual_network_acl_by","provider":{"alias":"bob"}}"#,
        r#"{"op":"peer_ping","peer":"a","count":1}"#,
        r#"{"op":"links","throughput":false}"#,
        r#"{"op":"list_requests"}"#,
        r#"{"op":"acl_get"}"#,
        r#"{"op":"serve_list"}"#,
        r#"{"op":"forward_list"}"#,
        r#"{"op":"files_list"}"#,
        r#"{"op":"export_redacted_log"}"#,
    ];
    const OPERATIONS: &[&str] = &[
        r#"{"op":"up"}"#,
        r#"{"op":"down"}"#,
        r#"{"op":"pair_cancel"}"#,
        r#"{"op":"withdraw_subnet_route_by","offer":{"bare":"office"}}"#,
        r#"{"op":"set_virtual_ip_rule_by","peer":{"alias":"bob"},"selector":{}}"#,
        r#"{"op":"set_subnet_rule_by","route_id":"office","peer":{"alias":"bob"},"selector":{}}"#,
        r#"{"op":"set_config","edit":"set_alias","alias":"desk"}"#,
        r#"{"op":"invite_one_time"}"#,
        r#"{"op":"invite_precode","max_uses":1,"ttl_secs":60}"#,
        r#"{"op":"invite_guest","services":["files"],"ttl_secs":60}"#,
        r#"{"op":"approve_request","applicant":"3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c","request_id":"0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a"}"#,
        r#"{"op":"reject_request","applicant":"3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c","request_id":"0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a"}"#,
        r#"{"op":"acl_set_service","service":"files","enabled":true}"#,
        r#"{"op":"acl_set_peer_rule","peer":"p","service":"files","allowed":true}"#,
        r#"{"op":"serve_add","target":"127.0.0.1:8080","allowed_peers":[]}"#,
        r#"{"op":"serve_remove","target":"127.0.0.1:8080"}"#,
        r#"{"op":"forward_add_bg","peer":"p","bind_addr":"127.0.0.1:0","target":"127.0.0.1:80","protocol":"tcp"}"#,
        r#"{"op":"forward_remove","id":"x"}"#,
        r#"{"op":"file_approve","task_id":"x"}"#,
        r#"{"op":"file_reject","task_id":"x"}"#,
        r#"{"op":"file_cancel","task_id":"x"}"#,
        r#"{"op":"file_resume","task_id":"x"}"#,
        r#"{"op":"file_abandon","task_id":"x"}"#,
        r#"{"op":"stream_resize","stream_id":1,"cols":80,"rows":24}"#,
        r#"{"op":"stream_close","stream_id":1}"#,
    ];
    const ADMINISTRATION: &[&str] = &[
        r#"{"op":"record_recovery_card_delivery","origin":[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0]}"#,
        r#"{"op":"acknowledge_recovery_saved"}"#,
        r#"{"op":"pair_start","alias":""}"#,
        r#"{"op":"pair_current"}"#,
        r#"{"op":"approve_subnet_route_by","offer":{"bare":"office"}}"#,
        r#"{"op":"set_config","edit":"set_operator","operator":"1001"}"#,
        r#"{"op":"set_config","edit":"clear_operator"}"#,
        r#"{"op":"join","credential":"not an invitation","precode":false}"#,
        r#"{"op":"open_archive","operation":{"kind":"backup_export"},"passphrase":"redacted"}"#,
        r#"{"op":"open_archive","operation":{"kind":"replacement_export"},"passphrase":"redacted"}"#,
        r#"{"op":"open_archive","operation":{"kind":"import","length":1},"passphrase":""}"#,
        r#"{"op":"recovery_card_export","passphrase":"redacted"}"#,
        r#"{"op":"recovery_card_export_paper","confirm_plaintext_paper":false}"#,
        r#"{"op":"leave_network","confirm":false}"#,
        r#"{"op":"reapply_after_removal"}"#,
        r#"{"op":"admin_action","action":{"kind":"custody_status"}}"#,
        r#"{"op":"admin_action","action":{"kind":"replacement_status"}}"#,
        r#"{"op":"admin_action","action":{"kind":"finalize_replacement","receipt":"invalid"}}"#,
        r#"{"op":"links","peer":"a","throughput":true}"#,
    ];
    let tier = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    let (mut client, task) = connect(server, {
        let tier = tier.clone();
        let calls = calls.clone();
        move |_| {
            calls.fetch_add(1, Ordering::Relaxed);
            Ok(context(
                [ReadOnly, Operator, Admin][tier.load(Ordering::Relaxed)],
            ))
        }
    });
    let groups = [READS, OPERATIONS, ADMINISTRATION];
    let tiers = [0, 1, 2, 0];
    for current in tiers {
        tier.store(current, Ordering::Relaxed);
        for (required, group) in groups.iter().enumerate() {
            for request in *group {
                let request = serde_json::from_str(request).unwrap();
                let response = connect_and_call(&mut client, request).await.unwrap();
                assert_eq!(
                    matches!(
                        response,
                        Response::Error {
                            code: Code::PermissionDenied,
                            ..
                        }
                    ),
                    current < required,
                    "{response:?}",
                );
            }
        }
    }
    assert_eq!(
        calls.load(Ordering::Relaxed),
        tiers.len() * groups.iter().map(|g| g.len()).sum::<usize>()
    );
    drop(client);
    finish(task).await;
}

#[cfg(unix)]
#[tokio::test]
async fn paused_source_requires_its_qualified_receipt_even_after_restart() -> Result<(), ClientError>
{
    use crate::{
        native_pairing::test_delivery::local_resources,
        resources::{Resource, ResourceUse},
    };
    use LocalApiAdminAction as Action;
    use LocalApiReplacementStatus as Status;

    let temp = tempfile::tempdir()?;
    let mut relay_config = iroh_relay::server::ServerConfig::default();
    relay_config.relay = Some(iroh_relay::server::RelayConfig::new((
        Ipv4Addr::LOCALHOST,
        0,
    )));
    let relay = iroh_relay::server::Server::spawn(relay_config).await?;
    let mut resources = local_resources();
    resources.replacement = Some(vec![Resource {
        url: relay.http_url().unwrap().to_string(),
        uses: [ResourceUse::DataRelay].into(),
        limitation: "replacement qualification loopback relay".to_owned(),
    }]);
    let profile = temp.path().join("source");
    let source =
        NativeClient::create_with_resources(&profile, Ipv4Addr::LOCALHOST, resources.clone())
            .await?;
    source.mark_recovery_exported().await?;
    source.acknowledge_recovery_saved().await?;
    let invitation = source
        .issue_precode(crate::service_policy::now() + 300, Some(1))
        .await?;
    let peer_dir = temp.path().join("peer");
    let peer =
        NativeClient::join_with_resources(&peer_dir, &invitation, Ipv4Addr::LOCALHOST, resources)
            .await?;
    assert_eq!(
        peer.request_admission(&invitation).await?,
        AdmissionStage::Complete
    );
    peer.close().await?;
    let path = temp.path().join("backup");
    let passphrase = "test-passphrase";
    source.prepare_node_replacement(&path, passphrase).await?;
    let stopped = || LocalApiServer::new_down(profile.clone(), None, LeaseRegistry::new());
    let request = |action| Request::AdminAction { action };
    let inspect = async |server: &LocalApiServer| {
        let reply = server
            .handle_request(&context(Admin), request(Action::ReplacementStatus))
            .await;
        let Response::AdminAction {
            result: LocalApiAdminResult::ReplacementStatus { replacement },
        } = reply
        else {
            panic!("expected replacement status: {reply:?}")
        };
        replacement
    };
    let server = stopped();
    let Status::SourcePaused { package_id } = inspect(&server).await else {
        panic!("source was not paused")
    };
    for (action, expected) in [
        (
            Action::AbortReplacement {
                package_id,
                target_not_activated: false,
            },
            Code::ConfirmationRequired,
        ),
        (
            Action::AbortReplacement {
                package_id: DigestId::from_bytes([0; 32]),
                target_not_activated: true,
            },
            Code::Conflict,
        ),
        (
            Action::FinalizeReplacement {
                receipt: "malformed".to_owned().into(),
            },
            Code::InvalidArgument,
        ),
    ] {
        assert!(matches!(
            server.handle_request(&context(Admin), request(action)).await,
            Response::Error { code, .. } if code == expected
        ));
    }
    assert!(profile.join("node.key").is_file());
    assert!(!profile.join("replacement.retired").exists());
    let destination = temp.path().join("target");
    let target = Arc::new(
        NativeClient::restore_node_replacement_from(
            &path,
            &destination,
            Ipv4Addr::LOCALHOST,
            passphrase,
        )
        .await?,
    );
    let restored = Arc::new(LocalApiServer::with_client(
        target.clone(),
        destination.clone(),
        LocalApiHostMode::Standalone,
        None,
        LeaseRegistry::new(),
    ));
    let (mut owner, task) = connect(restored.clone(), |_| Ok(context(Admin)));
    let pending = status(&mut owner, Stage::RestoringAuthorization).await;
    assert!(pending.active_services.is_empty());
    assert!(matches!(
        connect_and_call(&mut owner, Request::InviteOneTime).await?,
        Response::Error {
            code: Code::Internal,
            message,
        } if message == "could not create the one-time invitation"
    ));
    assert!(
        matches!(inspect(&restored).await, Status::TargetQualifying { package_id: id } if id == package_id)
    );
    // Let NativeClient discover the current peer and publish the receipt without
    // a LocalAPI activation request or an explicit SDK contact.
    let peer = NativeClient::open(&peer_dir, Ipv4Addr::LOCALHOST).await?;
    tokio::time::timeout(Duration::from_secs(30), async {
        let mut state = target.state_snapshot().await?;
        while !state.status.replacement_ready {
            state = target.observe_state(state.cursor).await?;
        }
        Ok::<(), ClientError>(())
    })
    .await??;
    let running = status(&mut owner, Stage::Running).await;
    assert_eq!(running.node_id, pending.node_id);
    assert_eq!(running.run_id, pending.run_id);
    assert!(matches!(
        connect_and_call(&mut owner, Request::InviteOneTime).await?,
        Response::Invitation { .. }
    ));
    let Status::TargetReady { receipt, .. } = inspect(&restored).await else {
        panic!("no verified receipt")
    };
    drop(owner);
    finish(task).await;
    restored.shutdown().await;
    drop(target);
    let reopened = LocalApiServer::with_client(
        Arc::new(NativeClient::open(&destination, Ipv4Addr::LOCALHOST).await?),
        destination,
        LocalApiHostMode::Standalone,
        None,
        LeaseRegistry::new(),
    );
    let Status::TargetReady { receipt: saved, .. } = inspect(&reopened).await else {
        panic!("receipt missing after restart")
    };
    assert_eq!(saved.as_str(), receipt.as_str());
    let mut invalid: crate::node_backup::ReplacementReceipt = serde_json::from_str(&saved)?;
    invalid.signature[0] ^= 1;
    assert!(matches!(
        server
            .handle_request(
                &context(Admin),
                request(Action::FinalizeReplacement {
                    receipt: serde_json::to_string(&invalid)?.into(),
                })
            )
            .await,
        Response::Error {
            code: Code::Conflict,
            ..
        }
    ));
    assert!(profile.join("node.key").is_file());
    for source in [server, stopped()] {
        let reply = source
            .handle_request(
                &context(Admin),
                request(Action::FinalizeReplacement {
                    receipt: saved.clone(),
                }),
            )
            .await;
        assert!(matches!(reply, Response::AdminAction {
            result: LocalApiAdminResult::ReplacementStatus {
                replacement: Status::SourceRetired { package_id: id }
            }
        } if id == package_id));
        assert!(profile.join("replacement.retired").is_file());
        assert!(!profile.join("node.key").exists());
    }
    reopened.shutdown().await;
    peer.close().await?;
    Ok(())
}

#[tokio::test]
async fn archive_open_is_bounded_and_authorized_again_after_each_body() {
    use crate::node_backup::MAX_NODE_BACKUP_FILE_LEN;

    assert_eq!(MAX_FRAME_BYTES, 8 * 1024 * 1024);
    assert!(matches!(
        local_frame::encode_frame_header(FrameKind::ControlJson, MAX_FRAME_BYTES + 1),
        Err(IpcError::FrameTooLarge { .. })
    ));
    let dir = tempfile::tempdir().unwrap();
    let server = |host| {
        Arc::new(LocalApiServer::unconfigured(
            dir.path().to_owned(),
            host,
            None,
            LeaseRegistry::new(),
        ))
    };
    let open = |operation| Request::OpenArchive {
        operation,
        passphrase: "archive test passphrase".to_owned().into(),
    };
    let import = |length| open(ArchiveOperation::Import { length });
    let (mut client, task) = connect(server(LocalApiHostMode::WindowsService), |_| {
        Ok(context(Admin))
    });
    for request in [import(1), open(ArchiveOperation::ReplacementExport)] {
        assert!(matches!(
            connect_and_call(&mut client, request).await.unwrap(),
            Response::Error {
                code: Code::Unsupported,
                ..
            }
        ));
    }
    drop(client);
    finish(task).await;

    let admin = Arc::new(AtomicBool::new(true));
    let daemon = server(LocalApiHostMode::UnixDaemon);
    let (mut client, task) = connect(daemon.clone(), {
        let admin = admin.clone();
        move |_| {
            Ok(context(if admin.load(Ordering::Acquire) {
                Admin
            } else {
                Operator
            }))
        }
    });
    let limit = MAX_NODE_BACKUP_FILE_LEN as u64;
    assert!(archive::valid_length(limit));
    for length in [0, limit + 1, u64::MAX] {
        assert!(matches!(
            connect_and_call(&mut client, import(length)).await.unwrap(),
            Response::Error {
                code: Code::InvalidArgument,
                ..
            }
        ));
    }
    // A complete transport containing a truncated envelope is not a receipt.
    let result = archive::upload(
        &mut client,
        br#"{"version":1,"ciphertext":""#,
        "archive test passphrase".to_owned().into(),
    )
    .await
    .unwrap();
    assert!(matches!(
        result,
        Response::Error {
            code: Code::InvalidArgument,
            ..
        }
    ));
    admin.store(false, Ordering::Release);
    assert!(matches!(
        connect_and_call(&mut client, import(1)).await.unwrap(),
        Response::Error {
            code: Code::PermissionDenied,
            ..
        }
    ));
    drop(client);
    finish(task).await;

    let (mut client, task) = connect(daemon.clone(), |_| Ok(context(Admin)));
    assert!(matches!(
        connect_and_call(&mut client, import(1)).await.unwrap(),
        Response::ArchiveReady { length: 1 }
    ));
    local_frame::write_binary_frame(&mut client, local_frame::BinaryChannelKind::FileChunk, b"{")
        .await
        .unwrap();
    assert!(matches!(
        task.await.unwrap(),
        Err(IpcError::ProtocolViolation(_))
    ));
    assert!(!dir.path().join("node").exists());
    assert!(matches!(daemon.state.read().await.node, Node::Unconfigured));
}

#[tokio::test]
async fn request_payload_cannot_elevate_identity_or_open_a_stream() {
    let dir = tempfile::tempdir().unwrap();
    let server = Arc::new(LocalApiServer::unconfigured(
        dir.path().to_owned(),
        LocalApiHostMode::Standalone,
        None,
        LeaseRegistry::new(),
    ));
    let (mut client, task) = connect(server.clone(), |_| Ok(context(ReadOnly)));
    let forged = serde_json::json!({
        "request_id": 11,
        "caller_id": "administrator",
        "tier": "admin",
        "request": { "op": "init", "alias": "must not be created" }
    });
    write_json_frame_with_timeout(&mut client, &forged, WRITE_TIMEOUT)
        .await
        .unwrap();
    let (_, payload) = FrameReader::new()
        .read_zeroizing_frame_with_limit(&mut client, MAX_FRAME_BYTES)
        .await
        .unwrap();
    assert!(matches!(
        serde_json::from_slice::<LocalApiServerMessage>(&payload).unwrap(),
        LocalApiServerMessage::Response {
            request_id: 11,
            result: Response::Error {
                code: Code::PermissionDenied,
                ..
            }
        }
    ));
    assert!(!dir.path().join("node").exists());
    drop(client);
    finish(task).await;

    let specs = [
        LocalApiStreamSpec::Terminal {
            peer: "peer".to_owned(),
            workspace: None,
            command: None,
            cols: 80,
            rows: 24,
        },
        LocalApiStreamSpec::ForwardForeground {
            peer: "peer".to_owned(),
            bind_addr: "127.0.0.1:0".to_owned(),
            target: "127.0.0.1:8080".to_owned(),
            protocol: "tcp".to_owned(),
        },
        LocalApiStreamSpec::FileSend {
            peer: "peer".to_owned(),
            relative_name: "test".to_owned(),
            total_bytes: 0,
            sha256_hex: "0".repeat(64),
        },
        LocalApiStreamSpec::FileRecv {
            task_id: "0".repeat(32),
        },
    ];
    for tier in [ReadOnly, Operator, Admin] {
        for spec in &specs {
            let (mut client, task) = connect(server.clone(), move |_| Ok(context(tier)));
            let response = connect_and_call(
                &mut client,
                Request::OpenStream {
                    stream: spec.clone(),
                },
            )
            .await
            .unwrap();
            let expected = if tier == ReadOnly {
                Code::PermissionDenied
            } else {
                Code::Unconfigured
            };
            assert!(matches!(response, Response::Error { code, .. } if code == expected));
            drop(client);
            finish(task).await;
        }
    }
}

pub(crate) async fn status(
    pipe: &mut (impl AsyncRead + AsyncWrite + Unpin),
    expected: Stage,
) -> LocalApiStatusDto {
    let Response::Status { snapshot } = connect_and_call(pipe, Request::Status).await.unwrap()
    else {
        panic!("expected status")
    };
    assert_eq!(snapshot.stage, expected);
    snapshot
}

pub(crate) async fn assert_pairing_resumed(
    pipe: &mut (impl AsyncRead + AsyncWrite + Unpin),
    expected: NodeId,
    issuer: &NativeClient,
) {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let Response::Status { snapshot } =
                connect_and_call(pipe, Request::Status).await.unwrap()
            else {
                panic!("expected resumed status")
            };
            assert_eq!(snapshot.node_id, Some(expected));
            if snapshot.stage == Stage::WaitingApproval {
                assert_eq!(
                    snapshot.pending_actions,
                    [LocalApiPendingAction::AdmissionApproval]
                );
                break;
            }
            assert_eq!(snapshot.stage, Stage::Contacting);
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    })
    .await
    .expect("resumed node must deliver its original application");
    let requests = issuer.requests_with_display_names().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].0.applicant.as_bytes(), expected.as_bytes());
}

#[cfg(unix)]
#[tokio::test]
async fn uds_pair_cancel_distinguishes_unpublished_and_saved_before_ack() -> Result<(), ClientError>
{
    use crate::{
        invitation_pairing::PairingInfo,
        native_pairing::test_delivery::{BlockedDelivery, LocalReceiver, issuer},
        unix_local_api::{UnixDaemonConfig, connect_unix_socket, run_unix_daemon},
    };

    let tmp = tempfile::tempdir()?;
    let issuer = Arc::new(issuer(&tmp.path().join("issuer")).await?);
    let config = UnixDaemonConfig {
        data_dir: tmp.path().join("data"),
        socket_path: tmp.path().join("run/api.sock"),
        operator_uid: None,
    };
    let _receiver = LocalReceiver::new(config.data_dir.join("node"));
    let shutdown = CancellationToken::new();
    let daemon = tokio::spawn(run_unix_daemon(config.clone(), shutdown.clone()));
    let mut cli = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(stream) = connect_unix_socket(&config.socket_path).await {
                break stream;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    let mut reader = connect_unix_socket(&config.socket_path).await?;
    assert!(matches!(
        connect_and_call(&mut reader, Request::PairCurrent).await?,
        Response::CurrentPairing { pairing_text: None }
    ));
    status(&mut reader, Stage::Unconfigured).await;
    for saved in [false, true] {
        let Response::PairingStarted { pairing_text } =
            connect_and_call(&mut cli, Request::PairStart { alias: None }).await?
        else {
            panic!("expected pairing")
        };
        let delivery = if saved {
            Some(BlockedDelivery::publish(&issuer, pairing_text.as_str()).await?)
        } else {
            None
        };
        // A newly attached caller reads the existing listener, without starting one.
        drop(reader);
        reader = connect_unix_socket(&config.socket_path).await?;
        let Response::CurrentPairing {
            pairing_text: Some(current),
        } = connect_and_call(&mut reader, Request::PairCurrent).await?
        else {
            panic!("expected the active pairing on the new connection");
        };
        assert_eq!(
            PairingInfo::decode(current.as_bytes())?.session_id(),
            PairingInfo::decode(pairing_text.as_bytes())?.session_id()
        );
        let public = status(&mut reader, Stage::Pairing).await;
        assert!(!serde_json::to_string(&public)?.contains("pairing_text"));
        assert!(matches!(
            connect_and_call(&mut cli, Request::PairCancel).await?,
            Response::Ok
        ));
        assert!(matches!(
            connect_and_call(&mut reader, Request::PairCurrent).await?,
            Response::CurrentPairing { pairing_text: None }
        ));
        let Some(delivery) = delivery else {
            status(&mut reader, Stage::Unconfigured).await;
            continue;
        };
        let node = delivery.node;
        delivery.cancelled().await;
        status(&mut reader, Stage::Down).await;
        assert!(matches!(
            connect_and_call(&mut cli, Request::PairStart { alias: None }).await?,
            Response::Error {
                code: Code::Conflict,
                ..
            }
        ));
        assert!(matches!(
            connect_and_call(&mut cli, Request::Up).await?,
            Response::Ok
        ));
        assert_pairing_resumed(&mut reader, node, &issuer).await;
    }
    shutdown.cancel();
    daemon.await??;
    Arc::try_unwrap(issuer).ok().unwrap().close().await?;
    Ok(())
}

#[tokio::test]
async fn pairing_retry_and_reapplication_stay_on_the_original_run() -> Result<(), ClientError> {
    use crate::native_pairing::test_delivery::{
        BlockedDelivery, EXTRA_HINT, LocalReceiver, issuer,
    };

    let tmp = tempfile::tempdir()?;
    let issuer = Arc::new(issuer(&tmp.path().join("issuer")).await?);
    let node = tmp.path().join("node");
    let _receiver = LocalReceiver::new(node.clone());
    let server = Arc::new(LocalApiServer::unconfigured(
        tmp.path().to_owned(),
        LocalApiHostMode::Standalone,
        None,
        LeaseRegistry::new(),
    ));
    let (mut pipe, worker) = connect(server.clone(), |_| Ok(context(Admin)));
    let Response::PairingStarted { pairing_text } =
        connect_and_call(&mut pipe, Request::PairStart { alias: None }).await?
    else {
        panic!("expected pairing")
    };
    let info = crate::invitation_pairing::PairingInfo::decode(pairing_text.as_bytes())?;
    let delivery = BlockedDelivery::publish(&issuer, &pairing_text).await?;
    let applicant = delivery.node;
    let original = fs::read(node.join("client.invitation"))?;
    drop(delivery); // Drop the pre-SAVE barrier without closing the listener.
    EXTRA_HINT
        .scope("192.0.2.1:4444".parse()?, async {
            assert_ne!(issuer.invitation().await?.encode()?, original);
            issuer.deliver_pairing(&info).await
        })
        .await?;
    assert_eq!(fs::read(node.join("client.invitation"))?, original);
    let first = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let Response::Status { snapshot } =
                connect_and_call(&mut pipe, Request::Status).await.unwrap()
            else {
                panic!("expected status")
            };
            if snapshot.stage == Stage::WaitingApproval {
                break snapshot;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    })
    .await?;
    assert_eq!(first.node_id, Some(applicant));
    let old = issuer.requests().await?.remove(0);
    issuer.reject(&old).await?;
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let reply = connect_and_call(&mut pipe, Request::Status).await.unwrap();
            if matches!(reply, Response::Status { snapshot } if snapshot.stage == Stage::Rejected) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    })
    .await?;
    assert!(issuer.requests().await?.is_empty());
    // Simulate the HostControl path, which only commits a fresh attempt.
    server
        .active()
        .await?
        .client
        .new_saved_manual_attempt()
        .await?;
    assert_pairing_resumed(&mut pipe, applicant, &issuer).await;
    assert_ne!(issuer.requests().await?[0].request_id, old.request_id);
    assert_eq!(
        status(&mut pipe, Stage::WaitingApproval).await.run_id,
        first.run_id
    );
    drop(pipe);
    finish(worker).await;
    server.shutdown().await;
    Arc::try_unwrap(issuer).ok().unwrap().close().await?;
    Ok(())
}

#[tokio::test]
async fn delayed_receipt_cannot_take_a_successor_and_failed_open_stays_down()
-> Result<(), ClientError> {
    use crate::native_pairing::test_delivery::{
        BlockedDelivery, LocalReceiver, issuer, local_resources,
    };

    let tmp = tempfile::tempdir()?;
    let issuer = Arc::new(issuer(&tmp.path().join("issuer")).await?);
    let old = NativePairing::start(
        tmp.path().join("old"),
        Ipv4Addr::LOCALHOST,
        local_resources(),
    )
    .await?;
    let delayed = old.completion();
    let invitation = issuer.invitation().await?;
    issuer
        .deliver_invitation(&old.information_snapshot()?, &invitation)
        .await?;
    assert_eq!(old.close().await?, PairingProfile::Saved);

    let _receiver = LocalReceiver::new(tmp.path().join("node"));
    let server = Arc::new(LocalApiServer::unconfigured(
        tmp.path().to_owned(),
        LocalApiHostMode::Standalone,
        None,
        LeaseRegistry::new(),
    ));
    let (mut cli, task) = connect(server.clone(), |_| Ok(context(Admin)));
    let Response::PairingStarted { pairing_text } =
        connect_and_call(&mut cli, Request::PairStart { alias: None }).await?
    else {
        panic!("expected a successor")
    };
    // Deliver the old event through the same transition worker as a live
    // receipt. Await its exit rather than relying on a scheduling delay.
    server
        .watch_pairing(async move { Some(delayed.await.expect("late receipt")) })?
        .await?;
    status(&mut cli, Stage::Pairing).await;
    let delivery = BlockedDelivery::publish(&issuer, pairing_text.as_str()).await?;
    let node = delivery.node;
    let key = tmp.path().join("node/node.key");
    let held = tmp.path().join("held-key");
    fs::rename(&key, &held)?;
    delivery.acknowledge().await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let Response::Status { snapshot } =
                connect_and_call(&mut cli, Request::Status).await.unwrap()
            else {
                panic!("expected status")
            };
            match snapshot.stage {
                Stage::Down => break,
                Stage::Pairing | Stage::Starting => {
                    tokio::time::sleep(Duration::from_millis(20)).await
                }
                unexpected => panic!("unexpected stage: {unexpected:?}"),
            }
        }
    })
    .await?;
    let Response::RedactedLog { text } =
        connect_and_call(&mut cli, Request::ExportRedactedLog { max_bytes: None }).await?
    else {
        panic!("expected diagnostic")
    };
    assert!(text.contains("could not reopen saved node"));
    fs::rename(held, key)?;
    assert!(matches!(
        connect_and_call(&mut cli, Request::Up).await?,
        Response::Ok
    ));
    assert_pairing_resumed(&mut cli, node, &issuer).await;
    drop(cli);
    finish(task).await;
    server.shutdown().await;
    Arc::try_unwrap(issuer).ok().unwrap().close().await?;
    Ok(())
}

#[tokio::test]
async fn cold_start_down_up_and_recovery_persistence() {
    let profile = tempfile::tempdir().unwrap();
    let server = Arc::new(LocalApiServer::unconfigured(
        profile.path().to_owned(),
        LocalApiHostMode::Standalone,
        None,
        LeaseRegistry::new(),
    ));
    let (mut client, task) = connect(server.clone(), |_| Ok(context(Admin)));
    assert!(
        status(&mut client, Stage::Unconfigured)
            .await
            .node_id
            .is_none()
    );
    assert!(matches!(
        connect_and_call(
            &mut client,
            Request::Init {
                alias: Some("Living room".to_owned()),
            }
        )
        .await
        .unwrap(),
        Response::Ok
    ));
    let running = status(&mut client, Stage::Running).await;
    assert_eq!(running.display_name.as_deref(), Some("Living room"));
    assert!(running.run_id.is_some());
    assert_eq!(
        status(&mut client, Stage::Running).await.run_id,
        running.run_id
    );
    assert_eq!(
        running.pending_actions,
        [LocalApiPendingAction::RecoveryCardExport]
    );
    let rejected = connect_and_call(
        &mut client,
        Request::RecoveryCardExportPaper {
            confirm_plaintext_paper: false,
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        rejected,
        Response::Error {
            code: Code::ConfirmationRequired,
            ..
        }
    ));
    async fn assert_conflict(client: &mut DuplexStream, request: Request) {
        let response = connect_and_call(client, request).await.unwrap();
        assert!(
            matches!(
                response,
                Response::Error {
                    code: Code::Conflict,
                    ..
                }
            ),
            "{response:?}"
        );
    }

    let paper = || Request::RecoveryCardExportPaper {
        confirm_plaintext_paper: true,
    };
    let Response::RecoveryCard { origin: stale, .. } =
        connect_and_call(&mut client, paper()).await.unwrap()
    else {
        panic!("expected paper recovery card")
    };
    // Rendering alone must not enable confirmation, even after reopening.
    assert_conflict(&mut client, Request::AcknowledgeRecoverySaved).await;
    for request in [Request::Down, Request::Up] {
        assert!(matches!(
            connect_and_call(&mut client, request).await.unwrap(),
            Response::Ok
        ));
    }
    assert_eq!(
        status(&mut client, Stage::Running).await.pending_actions,
        [LocalApiPendingAction::RecoveryCardExport]
    );
    let Response::RecoveryCard { card_text, origin } =
        connect_and_call(&mut client, paper()).await.unwrap()
    else {
        panic!("expected explicitly confirmed paper recovery card")
    };
    assert_ne!(stale, origin);
    assert_conflict(
        &mut client,
        Request::RecordRecoveryCardDelivery { origin: stale },
    )
    .await;
    assert_conflict(&mut client, Request::AcknowledgeRecoverySaved).await;
    let path = profile.path().join("paper-card");
    crate::windows_service::user_bridge::write_recovery_card_file(&path, &card_text).unwrap();
    assert!(matches!(
        server
            .handle_request(
                &context(Operator),
                Request::RecordRecoveryCardDelivery { origin }
            )
            .await,
        Response::Error {
            code: Code::PermissionDenied,
            ..
        }
    ));
    assert_conflict(&mut client, Request::AcknowledgeRecoverySaved).await;
    assert_eq!(
        status(&mut client, Stage::Running).await.pending_actions,
        [LocalApiPendingAction::RecoveryCardExport]
    );
    assert!(matches!(
        connect_and_call(&mut client, Request::RecordRecoveryCardDelivery { origin })
            .await
            .unwrap(),
        Response::Ok
    ));
    assert_eq!(
        status(&mut client, Stage::Running).await.pending_actions,
        [LocalApiPendingAction::ConfirmRecoveryCard]
    );
    assert!(matches!(
        connect_and_call(&mut client, Request::AcknowledgeRecoverySaved)
            .await
            .unwrap(),
        Response::Ok
    ));
    assert!(
        status(&mut client, Stage::Running)
            .await
            .pending_actions
            .is_empty()
    );

    assert!(profile.path().join("node/node.key").is_file());
    assert!(matches!(
        connect_and_call(&mut client, Request::Down).await.unwrap(),
        Response::Ok
    ));
    let paused = status(&mut client, Stage::Down).await;
    assert_eq!(paused.node_id, running.node_id);
    assert_eq!(paused.run_id, None);
    assert_eq!(
        paused.configuration_identity().unwrap(),
        LocalApiNodeIdentity::Configured(running.node_id.unwrap())
    );
    assert!(matches!(
        connect_and_call(&mut client, Request::Up).await.unwrap(),
        Response::Ok
    ));
    let reopened = status(&mut client, Stage::Running).await;
    assert!(running.node_id.is_some());
    assert_eq!(reopened.node_id, running.node_id);
    assert_eq!(reopened.network_id, running.network_id);
    assert!(reopened.run_id.is_some());
    assert_ne!(reopened.run_id, running.run_id);
    assert!(reopened.pending_actions.is_empty());

    drop(client);
    finish(task).await;
    server.shutdown().await;
}

#[tokio::test]
async fn config_edits_reopen_with_only_the_requested_change() {
    use serde_json::json;

    let profile = tempfile::tempdir().unwrap();
    let server = Arc::new(LocalApiServer::unconfigured(
        profile.path().to_owned(),
        LocalApiHostMode::Standalone,
        None,
        LeaseRegistry::new(),
    ));
    let (mut client, task) = connect(server.clone(), |_| Ok(context(Admin)));
    let operator = if cfg!(windows) { OPERATOR_SID } else { "1001" };
    let init = Request::Init {
        alias: Some("Living room".into()),
    };
    assert!(matches!(
        connect_and_call(&mut client, init).await.unwrap(),
        Response::Ok
    ));

    for request in [
        json!({"op":"set_config","alias":"mixed","operator":operator,"clear_operator":false}),
        json!({"op":"set_config","alias":"mixed","operator":null,"clear_operator":true}),
        json!({"op":"set_config","alias":null,"operator":null,"clear_operator":false}),
        json!({"op":"set_config"}),
        json!({"op":"set_config","edit":"set_alias"}),
        json!({"op":"set_config","edit":"set_alias","alias":"mixed","operator":operator}),
        json!({"op":"set_config","edit":"set_operator","operator":operator,"alias":"mixed"}),
        json!({"op":"set_config","edit":"clear_operator","alias":"mixed"}),
    ] {
        let (mut raw, rejected) = connect(server.clone(), |_| Ok(context(Admin)));
        let frame = json!({"request_id":1,"request":request});
        write_json_frame_with_timeout(&mut raw, &frame, WRITE_TIMEOUT)
            .await
            .unwrap();
        drop(raw);
        assert!(
            matches!(
                rejected.await.unwrap(),
                Err(IpcError::ProtocolViolation(message)) if message == "invalid LocalAPI request"
            ),
            "{frame}"
        );
    }

    async fn reopen(
        client: &mut DuplexStream,
        profile: &Path,
        alias: &str,
        operator: Option<Option<&str>>,
    ) {
        for request in [Request::Down, Request::Up] {
            assert!(matches!(
                connect_and_call(client, request).await.unwrap(),
                Response::Ok
            ));
        }
        let snapshot = status(client, Stage::Running).await;
        assert_eq!(snapshot.display_name.as_deref(), Some(alias));
        assert_eq!(snapshot.operator.as_deref(), operator.flatten());
        assert_eq!(
            LocalApiServer::load_operator(profile).unwrap(),
            operator.map(|id| id.map(str::to_owned))
        );
    }

    reopen(&mut client, profile.path(), "Living room", None).await;
    let (mut delegated, session) = connect(server.clone(), |_| Ok(context(Operator)));
    let rename = Request::SetConfig(ConfigEdit::SetAlias {
        alias: "Office".into(),
    });
    assert!(matches!(
        connect_and_call(&mut delegated, rename).await.unwrap(),
        Response::Ok
    ));
    drop(delegated);
    finish(session).await;
    reopen(&mut client, profile.path(), "Office", None).await;

    let assign = Request::SetConfig(ConfigEdit::SetOperator {
        operator: operator.to_owned(),
    });
    assert!(matches!(
        connect_and_call(&mut client, assign).await.unwrap(),
        Response::Ok
    ));
    reopen(&mut client, profile.path(), "Office", Some(Some(operator))).await;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            profile
                .path()
                .join(OPERATOR_SETTINGS)
                .metadata()
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    let clear = Request::SetConfig(ConfigEdit::ClearOperator {});
    assert!(matches!(
        connect_and_call(&mut client, clear).await.unwrap(),
        Response::Ok
    ));
    reopen(&mut client, profile.path(), "Office", Some(None)).await;
    drop(client);
    finish(task).await;
    server.shutdown().await;
}

fn peer(byte: u8, alias: &str) -> LocalApiPeerDto {
    LocalApiPeerDto {
        node_id: NodeId::from_bytes([byte; 32]),
        alias: Some(alias.to_owned()),
        role: MemberRoleDto::Member,
        online: false,
        active_services: vec![],
    }
}

#[test]
fn ambiguous_peer_lists_full_ids_and_exact_id_has_priority() {
    let peers = [peer(0xa0, "Desk A"), peer(0xa1, "Desk B")];
    let exact = peers[0].node_id.to_string();
    assert_eq!(
        commands::resolve_peer(&peers, &exact).unwrap(),
        peers[0].node_id
    );
    assert_eq!(
        commands::resolve_peer(&peers, "a1").unwrap(),
        peers[1].node_id
    );
    assert_eq!(
        commands::resolve_peer(&peers, "desk a").unwrap(),
        peers[0].node_id
    );
    for selector in ["a", "desk"] {
        let Failure(code, message) = commands::resolve_peer(&peers, selector).unwrap_err();
        assert_eq!(code, Code::AmbiguousPeer);
        for peer in &peers {
            assert!(message.contains(&peer.node_id.to_string()));
        }
    }
}

#[test]
fn short_peer_id_and_alias_prefixes_are_unioned_and_deduplicated() {
    let a = peer(0xa1, "A1 first");
    let b = peer(0xb0, "A1 other");
    assert_eq!(
        commands::resolve_peer(std::slice::from_ref(&a), "a1").unwrap(),
        a.node_id
    );
    let peers = [a, b];
    assert!(matches!(
        commands::resolve_peer(&peers, "a1"),
        Err(Failure(Code::AmbiguousPeer, _))
    ));
    let exact = peers[0].node_id.to_string();
    let mut peers = peers;
    peers[1].alias = Some(exact.clone());
    assert_eq!(
        commands::resolve_peer(&peers, &exact).unwrap(),
        peers[0].node_id
    );
    assert!(matches!(
        commands::resolve_peer(&peers[1..], &exact),
        Err(Failure(Code::PeerNotFound, _))
    ));
}

async fn native_fixture(profile: &Path) -> (Arc<NativeClient>, NodeId) {
    use crate::{daily_management::ManagementAction, native_network::NativeNetwork};
    let dir = profile.join("node");
    let mut node = NativeNetwork::create(&dir).await.unwrap();
    let peer = p2panda_core::SigningKey::generate().verifying_key();
    let mut session = node.begin_management_session();
    node.manage(&mut session, ManagementAction::AddMember(peer))
        .await
        .unwrap();
    node.close().await;
    let client = open_ready_fixture(profile).await;
    (Arc::new(client), NodeId::from_bytes(*peer.as_bytes()))
}

async fn open_ready_fixture(profile: &Path) -> NativeClient {
    let client = NativeClient::open(profile.join("node"), BIND)
        .await
        .unwrap();
    let card = client
        .render_recovery_paper(crate::recovery_card::PlaintextPaperConfirmation::Confirmed)
        .await
        .unwrap();
    crate::native_files::write_private(&profile.join("fixture-card"), card.as_bytes()).unwrap();
    client.mark_recovery_exported().await.unwrap();
    client.acknowledge_recovery_saved().await.unwrap();
    client
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn stream_row_distinguishes_eligible_session_saved_master_and_installed_host() {
    use crate::{linux_desktop_session::SessionKind, linux_desktop_stream::LinuxDesktopStreamHost};
    use miocube_types::host_ipc::{AclService, AclServiceSummary};

    async fn row(client: &NativeClient, session: SessionKind) -> AclServiceSummary {
        host_features::read_host_features(client, true, session.can_host_desktop_stream())
            .await
            .local_acl
            .unwrap()
            .services
            .into_iter()
            .find(|row| row.service == AclService::DesktopStream)
            .unwrap()
    }

    let profile = tempfile::tempdir().unwrap();
    let dir = profile.path().join("node");
    let (client, peer) = native_fixture(profile.path()).await;
    for session in [
        SessionKind::X11,
        SessionKind::Wayland,
        SessionKind::Headless,
    ] {
        let before = row(&client, session).await;
        assert_eq!(before.supported, session == SessionKind::X11);
        assert!(!before.enabled);
        assert_eq!(before.active, Some(false));
    }
    let host = || Arc::new(LinuxDesktopStreamHost::new().unwrap());
    client
        .set_desktop_stream_host_enabled(true, Some(host()))
        .await
        .unwrap();
    client
        .set_desktop_stream_member_allowed(peer.to_string().parse().unwrap(), true)
        .await
        .unwrap();
    Arc::into_inner(client).unwrap().close().await.unwrap();

    let client = NativeClient::open(&dir, BIND).await.unwrap();
    let saved = row(&client, SessionKind::Headless).await;
    assert!(!saved.supported && saved.enabled);
    assert_eq!(saved.active, Some(false));
    assert!(saved.members_default_allow);
    assert_eq!(saved.peer_rules.get(&peer), None);
    let eligible = row(&client, SessionKind::X11).await;
    assert!(eligible.supported && eligible.enabled);
    assert_eq!(eligible.active, Some(false));
    assert!(client.restore_desktop_stream_host(host()).await.unwrap());
    let active = row(&client, SessionKind::Headless).await;
    assert!(active.supported && active.enabled);
    assert_eq!(active.active, Some(true));
    client
        .set_desktop_stream_host_enabled(false, None)
        .await
        .unwrap();
    let off = row(&client, SessionKind::X11).await;
    assert!(off.supported && !off.enabled);
    assert_eq!(off.active, Some(false));
    let detached = row(&client, SessionKind::Headless).await;
    assert!(detached.supported && !detached.enabled);
    assert_eq!(detached.active, Some(false));
    assert!(detached.members_default_allow);
    assert_eq!(detached.peer_rules.get(&peer), None);
    client.close().await.unwrap();
}

#[tokio::test]
async fn serve_remote_target_lifecycle_and_diagnostics_over_duplex() {
    let profile = tempfile::tempdir().unwrap();
    let (native, peer) = native_fixture(profile.path()).await;
    let server = Arc::new(LocalApiServer::with_client(
        native,
        profile.path().to_owned(),
        LocalApiHostMode::Standalone,
        None,
        LeaseRegistry::new(),
    ));
    let (mut pipe, task) = connect(server.clone(), |_| Ok(context(Operator)));
    assert!(matches!(
        connect_and_call(&mut pipe, Request::Ping { seq: 42 })
            .await
            .unwrap(),
        Response::Pong { seq: 42 }
    ));
    let Response::Netcheck { report } = connect_and_call(&mut pipe, Request::Netcheck)
        .await
        .unwrap()
    else {
        panic!("expected netcheck")
    };
    assert!(report.diagnostics_redacted);
    let target = "127.0.0.1:8080".to_owned();
    assert!(matches!(
        connect_and_call(
            &mut pipe,
            Request::ServeAdd {
                target: target.clone(),
                label: Some("demo".to_owned()),
                allowed_peers: vec![peer.to_string()],
            }
        )
        .await
        .unwrap(),
        Response::Ok
    ));
    let Response::Serve { entries } = connect_and_call(&mut pipe, Request::ServeList)
        .await
        .unwrap()
    else {
        panic!("expected serve entries")
    };
    assert_eq!(
        entries,
        vec![LocalApiServeEntryDto {
            enabled: true,
            master_enabled: false,
            target: target.clone(),
            label: Some("demo".to_owned()),
            allowed_peers: vec![peer],
        }]
    );
    for (address, expected) in [
        ("tcp://127.0.0.1:8080", Code::Conflict),
        ("udp://127.0.0.1:0", Code::InvalidArgument),
        ("tcp://192.0.2.1:8080", Code::InvalidArgument),
        ("http://127.0.0.1:8080", Code::InvalidArgument),
    ] {
        let response = connect_and_call(
            &mut pipe,
            Request::ServeAdd {
                target: address.to_owned(),
                label: None,
                allowed_peers: vec![],
            },
        )
        .await
        .unwrap();
        assert!(matches!(response, Response::Error { code, .. } if code == expected));
    }
    assert!(matches!(
        connect_and_call(
            &mut pipe,
            Request::ServeRemove {
                target: "udp://127.0.0.1:8080".into(),
            },
        )
        .await
        .unwrap(),
        Response::Error {
            code: Code::NotFound,
            ..
        }
    ));
    assert!(matches!(
        connect_and_call(&mut pipe, Request::ServeRemove { target })
            .await
            .unwrap(),
        Response::Ok
    ));
    assert!(
        matches!(connect_and_call(&mut pipe, Request::ServeList).await.unwrap(), Response::Serve { entries } if entries.is_empty())
    );
    drop(pipe);
    finish(task).await;
    server.shutdown().await;
}

#[tokio::test]
async fn concurrent_serve_edits_merge_with_protocol_replacement() -> Result<(), ClientError> {
    use crate::{
        client_commands::{Command, dispatch},
        forwarding::{Protocol, ServeProtocol, ServeRuleError, ServeWhitelist},
    };

    let profile = tempfile::tempdir()?;
    let (native, peer) = native_fixture(profile.path()).await;
    let server = LocalApiServer::with_client(
        native.clone(),
        profile.path().to_owned(),
        LocalApiHostMode::Standalone,
        None,
        LeaseRegistry::new(),
    );
    let admin = context(Admin);
    let target = "127.0.0.1:8001".parse()?;
    commands::add_host_serve_rule(&native, "127.0.0.1:8001", Some("keep"), &[peer]).await?;
    let id = native.serve_whitelist().rules()[0].id.clone();
    commands::set_host_serve_rule_enabled(&native, &id, false).await?;
    let disabled = native.serve_whitelist();
    native
        .enable_forwarding(Protocol::Tcp, vec![target])
        .await?;
    assert_eq!(native.serve_whitelist(), disabled);
    native.disable_forwarding(Protocol::Tcp).await?;
    let error = dispatch(
        &native,
        Command::ForwardEnable {
            protocol: Protocol::Tcp,
            targets: vec![target, "192.0.2.1:8002".parse()?],
            allowed_peers: vec![],
        },
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.downcast_ref::<ServeRuleError>(),
        Some(&ServeRuleError::InvalidRule)
    );
    assert_eq!(native.serve_whitelist(), disabled);
    assert_eq!(
        native.forwarding_status()["services"][0]["master_enabled"],
        false
    );
    commands::add_host_serve_rule(&native, "udp://127.0.0.1:8001", None, &[]).await?;

    // Queue the old target's removal and the command before either can write.
    // A snapshot taken by either caller would now lose the other's change.
    let runtime = native.runtime();
    let node = runtime.node.lock().await;
    let allowed = [peer];
    let (removed, replaced, added, host_added, ()) = tokio::join!(
        biased;
        server.handle_request(&admin, Request::ServeRemove {
            target: "udp://127.0.0.1:8001".into(),
        }),
        dispatch(&native, Command::ForwardEnable {
            protocol: Protocol::Tcp,
            targets: vec![target, target],
            allowed_peers: vec![],
        }),
        server.handle_request(&admin, Request::ServeAdd {
            target: "udp://127.0.0.1:8002".into(),
            label: None,
            allowed_peers: vec![],
        }),
        commands::add_host_serve_rule(&native, "udp://127.0.0.1:8003", None, &allowed),
        async { drop(node) },
    );
    assert!(matches!(removed, Response::Ok));
    assert!(matches!(added, Response::Ok));
    host_added?;
    assert_eq!(replaced?["services"][0]["master_enabled"], true);
    let live = native.serve_whitelist();
    assert_eq!(live.rules().len(), 3);
    let tcp = live.rules().iter().find(|rule| rule.id == id).unwrap();
    assert!(tcp.enabled && tcp.allowed_peers.is_empty());
    assert_eq!(tcp.name, "keep");
    for port in [8002, 8003] {
        assert!(
            live.rules()
                .iter()
                .any(|rule| rule.protocol == ServeProtocol::Udp && rule.target.port() == port)
        );
    }
    let saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(profile.path().join("node/serve.json"))?)?;
    assert_eq!(saved["tcp_enabled"], true);
    assert_eq!(
        serde_json::from_value::<ServeWhitelist>(saved["rules"].clone())?,
        live
    );
    assert!(matches!(
        commands::set_host_serve_rule_enabled(&native, "missing", true).await,
        Err(Failure(Code::NotFound, _))
    ));
    assert!(matches!(
        commands::remove_host_serve_rule(&native, "missing").await,
        Err(Failure(Code::NotFound, _))
    ));
    assert_eq!(native.serve_whitelist(), live);
    server.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn serve_restart_keeps_only_committed_rules_and_master_switches() {
    let profile = tempfile::tempdir().unwrap();
    let (native, peer) = native_fixture(profile.path()).await;
    let node_dir = profile.path().join("node");
    let admin = context(Admin);
    let server = Arc::new(LocalApiServer::with_client(
        native.clone(),
        profile.path().to_owned(),
        LocalApiHostMode::Standalone,
        None,
        LeaseRegistry::new(),
    ));
    let add = async |target: &str, label: &str| {
        server
            .handle_request(
                &admin,
                Request::ServeAdd {
                    target: target.to_owned(),
                    label: Some(label.to_owned()),
                    allowed_peers: vec![peer.to_string()],
                },
            )
            .await
    };
    // A directory at the destination prevents the staged file from replacing it.
    let path = node_dir.join("serve.json");
    fs::create_dir(&path).unwrap();
    assert!(matches!(
        add("127.0.0.1:8999", "not committed").await,
        Response::Error {
            code: Code::Internal,
            ..
        }
    ));
    fs::remove_dir(&path).unwrap();
    assert!(native.serve_whitelist().rules().is_empty());

    // Adding a target does not turn its protocol on. Both masters must be
    // on before exercising the post-commit failures and explicit shutdown.
    for protocol in [
        crate::forwarding::Protocol::Tcp,
        crate::forwarding::Protocol::Udp,
    ] {
        native.set_forwarding_master(protocol, true).await.unwrap();
    }
    // The directory flush follows rename; the rule must survive that failure.
    #[cfg(unix)]
    let sync = crate::native_files::faults::Fault::DirectorySync.inject(&node_dir);
    let first = add("127.0.0.1:8001", "active TCP").await;
    #[cfg(unix)]
    {
        drop(sync);
        assert!(matches!(
            first,
            Response::Error { code: Code::SavedApplyPending, message }
                if message.contains("saved") && !message.contains("injected")
        ));
    }
    #[cfg(not(unix))]
    assert!(matches!(first, Response::Ok));
    assert_eq!(native.serve_whitelist().rules().len(), 1);
    assert!(
        crate::native_forwarding::ServeConfig::load(&node_dir)
            .unwrap()
            .provider_enabled(crate::forwarding::Protocol::Tcp)
    );
    for (target, label) in [
        ("127.0.0.1:8002", "disabled TCP"),
        ("udp://[::1]:8003", "UDP behind master gate"),
    ] {
        assert!(matches!(add(target, label).await, Response::Ok));
    }
    let mut expected = native.serve_whitelist();
    let disabled_id = expected.rules()[1].id.clone();
    commands::set_host_serve_rule_enabled(&native, &disabled_id, false)
        .await
        .unwrap();
    expected.set_enabled(&disabled_id, false).unwrap();
    for (service, enabled) in [
        (AclService::TcpForward, false),
        (AclService::TcpForward, true),
        (AclService::UdpForward, false),
    ] {
        let records = node_dir.join("services.records");
        let previous = node_dir.join("previous.records");
        // The last switch must survive restart even if publishing the signed
        // declaration fails after serve.json is replaced.
        if service == AclService::UdpForward {
            fs::rename(&records, &previous).unwrap();
            fs::create_dir(&records).unwrap();
        }
        let reply = server
            .handle_request(
                &admin,
                Request::AclSetService {
                    service: service.as_str().to_owned(),
                    enabled,
                },
            )
            .await;
        if service == AclService::UdpForward {
            fs::remove_dir(&records).unwrap();
            fs::rename(&previous, &records).unwrap();
            assert!(matches!(
                reply,
                Response::Error { code: Code::SavedApplyPending, message }
                    if !message.contains("services.records")
            ));
        } else {
            assert!(matches!(reply, Response::Ok));
        }
        assert_eq!(native.serve_whitelist(), expected);
        assert!(matches!(
            server.handle_request(&admin, Request::AclGet).await,
            Response::Acl { services } if services.iter().any(|row| {
                row.service == service.as_str() && row.enabled == enabled
            })
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let permissions = std::fs::metadata(node_dir.join("serve.json"))
            .unwrap()
            .permissions();
        assert_eq!(permissions.mode() & 0o777, 0o600);
    }
    drop(native);
    let (mut pipe, task) = connect(server.clone(), |_| Ok(context(Admin)));
    assert!(matches!(
        connect_and_call(&mut pipe, Request::Down).await.unwrap(),
        Response::Ok
    ));
    status(&mut pipe, Stage::Down).await;
    assert!(matches!(
        connect_and_call(&mut pipe, Request::Up).await.unwrap(),
        Response::Ok
    ));
    let resumed = server.active().await.unwrap().client;
    assert_serve_configuration(&resumed, &expected, peer).await;
    drop(resumed);
    drop(pipe);
    finish(task).await;
    server.shutdown().await;

    let restarted = NativeClient::open(&node_dir, BIND).await.unwrap();
    assert_serve_configuration(&restarted, &expected, peer).await;
    restarted.close().await.unwrap();
}

async fn assert_serve_configuration(
    native: &NativeClient,
    expected: &crate::forwarding::ServeWhitelist,
    peer: NodeId,
) {
    assert_eq!(&native.serve_whitelist(), expected);
    let features = commands::read_host_features(native, false, false).await;
    let acl = features.local_acl.unwrap();
    for (service, enabled) in [
        (AclService::TcpForward, true),
        (AclService::UdpForward, false),
    ] {
        let row = acl
            .services
            .iter()
            .find(|row| row.service == service)
            .unwrap();
        assert_eq!(row.enabled, enabled);
    }
    let [tcp, disabled, udp] = features.serve_rules.as_deref().unwrap() else {
        panic!("expected all three Serve rules");
    };
    assert!(tcp.enabled && !disabled.enabled && udp.enabled);
    assert!(tcp.master_enabled && disabled.master_enabled && !udp.master_enabled);
    assert!(
        features
            .serve_rules
            .as_deref()
            .unwrap()
            .iter()
            .all(|rule| rule.allowed_peers == vec![peer])
    );
    let forwarding = native.forwarding_status();
    assert_eq!(
        forwarding["services"][0]["targets"],
        serde_json::json!(["127.0.0.1:8001"])
    );
    assert!(forwarding["services"][1]["targets"].is_null());
    let status = native.service_status().await.unwrap();
    for (service, enabled) in [
        (AclService::TcpForward, true),
        (AclService::UdpForward, false),
    ] {
        assert!(
            status["declarations"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| { row["service"] == service.as_str() && row["enabled"] == enabled })
        );
    }
}

#[tokio::test]
async fn acl_switches_and_host_activity_describe_the_same_providers() {
    use crate::{
        clipboard::ClipboardCapability,
        forwarding::Protocol,
        native_file_transfer::ReceiveDirectory,
        virtual_network::tun::{InMemoryTun, TunConfig, TunDriver},
    };

    let profile = tempfile::tempdir().unwrap();
    let (native, peer) = native_fixture(profile.path()).await;
    let runtime = native.runtime();
    runtime
        .clipboard
        .set_clipboard_capability_probe(Arc::new(|| ClipboardCapability::available("test")));
    // Stop between configuring the receiver and publishing its signed declaration.
    runtime
        .files
        .enable(ReceiveDirectory::Fixed(profile.path().join("received")))
        .await
        .unwrap();
    assert!(!native.files_enabled());
    native
        .set_forwarding_master(Protocol::Tcp, true)
        .await
        .unwrap();
    native
        .set_forwarding_master(Protocol::Udp, false)
        .await
        .unwrap();
    native
        .enable_web(vec!["http://127.0.0.1:8080".into()], vec![])
        .await
        .unwrap();
    let server = LocalApiServer::with_client(
        native.clone(),
        profile.path().to_owned(),
        LocalApiHostMode::Standalone,
        None,
        LeaseRegistry::new(),
    );
    let admin = context(Admin);
    assert!(matches!(
        server
            .handle_request(
                &admin,
                Request::AclSetPeerRule {
                    peer: peer.to_string(),
                    service: "files".to_owned(),
                    allowed: true,
                }
            )
            .await,
        Response::Ok
    ));
    let Response::Acl { services: cli } = server.handle_request(&admin, Request::AclGet).await
    else {
        panic!("expected configured service switches");
    };
    let acl = host_features::read_host_features(&native, true, true)
        .await
        .local_acl
        .unwrap();
    let expected = [
        (AclService::Files, true, true, false),
        (AclService::Clipboard, true, false, false),
        (AclService::TcpForward, true, true, false),
        (AclService::UdpForward, true, false, false),
        (AclService::Web, true, true, true),
        (AclService::Terminal, false, false, false),
        (AclService::DesktopInput, false, false, false),
        (AclService::DesktopStream, true, false, false),
        (AclService::Notifications, false, false, false),
    ];
    assert_eq!(cli.len(), expected.len());
    assert_eq!(acl.services.len(), expected.len());
    for (service, supported, configured, active) in expected {
        let switch = cli.iter().find(|r| r.service == service.as_str()).unwrap();
        let host = acl.services.iter().find(|r| r.service == service).unwrap();
        assert_eq!(switch.enabled, configured, "{service:?}");
        assert_eq!(
            (host.supported, host.enabled, host.active),
            (supported, configured, Some(active)),
            "{service:?}"
        );
        assert_eq!(host.peer_rules, switch.peer_rules);
        if service == AclService::Files {
            assert_eq!(switch.peer_rules.get(&peer), Some(&true));
        }
    }
    let assert_activity = async |running: bool| {
        let Response::Status { snapshot } = server.handle_request(&admin, Request::Status).await
        else {
            panic!("expected local status");
        };
        let Response::VirtualNetworkStatus { status } = server
            .handle_request(&admin, Request::VirtualNetworkStatus)
            .await
        else {
            panic!("expected route status");
        };
        assert!(status.enabled);
        assert_eq!(status.running, running);
        let mut expected = vec!["web"];
        if status.running {
            expected.push("virtual_network");
        }
        assert_eq!(snapshot.active_services, expected);
        status.unsupported_reason
    };
    let (closed, _) = InMemoryTun::new(TunConfig::default());
    closed.close().await.unwrap();
    native
        .install_test_virtual_network_tun(Arc::new(closed), false)
        .await;
    assert!(matches!(
        server
            .handle_request(&admin, Request::SetVirtualNetworkEnabled { enabled: true })
            .await,
        Response::Error { code: Code::SavedApplyPending, message }
            if message.contains("saved") && !message.contains("TUN")
    ));
    assert!(
        assert_activity(false)
            .await
            .is_some_and(|reason| !reason.is_empty())
    );

    // A signed pool change also commits before local activation. Stage a
    // second closed device so the new pool cannot open a platform TUN.
    let (closed, _) = InMemoryTun::new(TunConfig::default());
    closed.close().await.unwrap();
    runtime
        .virtual_network
        .stage_test_tun_for_retry(Arc::new(closed));
    assert!(
        assert_activity(false)
            .await
            .unwrap()
            .contains("MioCube TUN is closed")
    );
    let reply = call_virtual_network(
        &native,
        Admin,
        UserControlRequest::SetVirtualNetworkPool {
            ipv4_cidr: "100.80.0.0/16".into(),
            ula_prefix: None,
        },
    )
    .await
    .unwrap_or_else(Into::into);
    assert!(matches!(
        reply,
        UserControlResponse::CodedError { code, message }
            if code == "saved_apply_pending" && !message.contains("TUN")
    ));
    assert_eq!(
        native.virtual_network_status().await.pool.ipv4_cidr,
        "100.80.0.0/16"
    );
    let (driver, _) = InMemoryTun::new(TunConfig::default());
    let driver = Arc::new(driver);
    native
        .install_test_virtual_network_tun(driver.clone(), false)
        .await;
    assert_eq!(assert_activity(true).await, None);

    driver.close().await.unwrap();
    let _ = assert_activity(false).await;
    let (replacement, _) = InMemoryTun::new(TunConfig::default());
    native
        .install_test_virtual_network_tun(Arc::new(replacement), false)
        .await;
    assert_eq!(assert_activity(true).await, None);

    let old: AclServiceSummary = serde_json::from_value(serde_json::json!({
        "service": "files", "supported": true, "enabled": true, "peer_rules": {}
    }))
    .unwrap();
    assert_eq!(old.active, None);
    server.shutdown().await;
}

#[tokio::test]
async fn clipboard_peer_revoke_at_capacity_preserves_other_grants() {
    use crate::service_policy::{Service, ServiceRule};
    use p2panda_core::SigningKey;

    let profile = tempfile::tempdir().unwrap();
    let (client, peer) = native_fixture(profile.path()).await;
    let key = commands::key(peer).unwrap();
    let others: std::collections::BTreeSet<_> = (0..255)
        .map(|_| SigningKey::generate().verifying_key())
        .collect();
    let mut allowed = others.clone();
    allowed.insert(key);
    let revision = client
        .set_service_rule(
            client.status().await.node.node_id,
            Service::Clipboard,
            None,
            ServiceRule {
                allowed,
                guests: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let server = LocalApiServer::with_client(
        client.clone(),
        profile.path().to_owned(),
        LocalApiHostMode::Standalone,
        None,
        LeaseRegistry::new(),
    );
    let response = server
        .handle_request(
            &context(Admin),
            Request::AclSetPeerRule {
                peer: peer.to_string(),
                service: "clipboard".to_owned(),
                allowed: false,
            },
        )
        .await;
    assert!(matches!(response, Response::Ok), "{response:?}");
    let saved = client
        .service_rule_status(Service::Clipboard)
        .await
        .unwrap();
    assert!(saved.revision.is_some() && saved.revision != Some(revision));
    assert_eq!(
        saved.rule,
        ServiceRule {
            guests: true,
            allowed: others,
            denied: [key].into(),
            ..Default::default()
        }
    );
    server.shutdown().await;
}

#[tokio::test]
async fn notification_switch_and_peer_rules_require_operator_and_only_publish_aggregates() {
    use crate::service_policy::Service;

    let profile = tempfile::tempdir().unwrap();
    let (client, peer) = native_fixture(profile.path()).await;
    let server = LocalApiServer::with_client(
        client.clone(),
        profile.path().to_owned(),
        LocalApiHostMode::Standalone,
        None,
        LeaseRegistry::new(),
    );
    let reader = context(ReadOnly);
    let switch = |enabled| Request::AclSetService {
        service: "notifications".into(),
        enabled,
    };
    let rule = |allowed| Request::AclSetPeerRule {
        peer: peer.to_string(),
        service: "notifications".into(),
        allowed,
    };
    for request in [switch(true), switch(false), rule(true), rule(false)] {
        assert!(matches!(
            server.handle_request(&reader, request).await,
            Response::Error {
                code: Code::PermissionDenied,
                ..
            }
        ));
    }

    let acl = async || {
        let Response::Acl { services } = server.handle_request(&reader, Request::AclGet).await
        else {
            panic!("expected local ACL");
        };
        services
            .into_iter()
            .find(|row| row.service == "notifications")
            .unwrap()
    };
    let initial = acl().await;
    assert!(!initial.enabled && initial.peer_rules.is_empty());
    for (tier, allowed) in [(Operator, true), (Admin, false)] {
        assert!(matches!(
            server.handle_request(&context(tier), rule(allowed)).await,
            Response::Ok
        ));
        let row = acl().await;
        assert_eq!(row.peer_rules.get(&peer), Some(&allowed));
        assert!(!row.enabled, "a peer rule must not enable sharing");
        let saved = client
            .service_rule_status(Service::Notifications)
            .await
            .unwrap();
        assert_eq!(
            saved.rule.allows_member(commands::key(peer).unwrap()),
            allowed
        );
        assert!(!saved.rule.guests);
    }

    // No interactive bridge is attached. The switch is not a capture grant.
    for (tier, enabled) in [(Operator, true), (Admin, false), (Operator, false)] {
        let result = server.handle_request(&context(tier), switch(enabled)).await;
        assert!(matches!(result, Response::Ok), "{result:?}");
        assert_eq!(acl().await.enabled, enabled);
        let Response::Status { snapshot } = server.handle_request(&reader, Request::Status).await
        else {
            panic!("expected read-only status");
        };
        assert_eq!(snapshot.access_tier, ReadOnly);
        assert!(
            !snapshot
                .active_services
                .iter()
                .any(|s| s == "notifications")
        );
        let status = client.notification_status();
        assert_eq!(snapshot.notifications, status);
        assert_eq!(
            serde_json::to_value(&snapshot).unwrap()["notifications"],
            serde_json::json!({
                "enabled": enabled,
                "capture": status.capture,
                "receive": status.receive,
                "popup": status.popup,
                "active_subscriptions": 0,
                "visible_cards": 0,
            })
        );
    }
    server.shutdown().await;
    let Response::Status { snapshot } = server.handle_request(&reader, Request::Status).await
    else {
        panic!("expected offline status");
    };
    assert_eq!(snapshot.notifications, NotificationHostStatus::default());
}

#[tokio::test]
async fn peer_and_acl_capabilities_wait_for_the_rejoined_provider() -> Result<(), ClientError> {
    use crate::{
        daily_management::ManagementAction,
        resources::{ResourceConfig, ResourceTable},
        service_policy::{Service::DesktopInput, ServiceAction, ServiceRule, now},
    };
    use p2panda_core::{Hash, VerifyingKey};

    async fn check(
        server: &LocalApiServer,
        observer: &NativeClient,
        provider: VerifyingKey,
        declaration: Option<(Hash, bool)>,
        permission: (bool, Option<DigestId>),
    ) {
        let id = NodeId::from_bytes(*provider.as_bytes());
        let Response::Peers { peers } =
            server.handle_request(&context(Admin), Request::Peers).await
        else {
            panic!("expected peers");
        };
        let peer = peers.iter().find(|peer| peer.node_id == id).unwrap();
        let enabled = declaration.map(|(_, enabled)| enabled);
        assert_eq!(
            peer.active_services.iter().any(|s| s == "desktop_input"),
            enabled == Some(true)
        );
        let acl = commands::query_remote_acl(observer).await.unwrap();
        let row = acl
            .services
            .iter()
            .find(|row| row.provider == id && row.service == AclService::DesktopInput)
            .unwrap();
        assert_eq!(row.supported, enabled.map(|_| true));
        assert_eq!(row.enabled, enabled);
        assert_eq!((row.allowed, row.saved_revision), permission);

        let status = observer.service_status().await.unwrap();
        let provider = serde_json::json!(provider);
        let rows: Vec<_> = status["declarations"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|d| d["provider"] == provider && d["service"] == "desktop_input")
            .collect();
        if let Some((revision, enabled)) = declaration {
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["revision"], serde_json::json!(revision));
            assert_eq!(rows[0]["enabled"], enabled);
        } else {
            assert!(rows.is_empty());
        }
    }

    let profile = tempfile::tempdir()?;
    let config = ResourceConfig::with_defaults(ResourceTable {
        revision: 2,
        resources: vec![],
    });
    let observer = Arc::new(
        NativeClient::create_with_resources(
            profile.path().join("node"),
            Ipv4Addr::LOCALHOST,
            config.clone(),
        )
        .await?,
    );
    observer
        .export_recovery_card(Some("test-passphrase"))
        .await?;
    observer.acknowledge_recovery_saved().await?;
    let invitation = observer.issue_precode(now() + 300, Some(1)).await?;
    let provider = NativeClient::join_with_resources(
        profile.path().join("provider"),
        &invitation,
        Ipv4Addr::LOCALHOST,
        config,
    )
    .await?;
    assert_eq!(
        provider.request_admission(&invitation).await?,
        AdmissionStage::Complete
    );
    let id = provider.status().await.node.node_id;

    // Drive full exchanges explicitly, without the LocalAPI background sync worker.
    let server = LocalApiServer::unconfigured(
        profile.path().to_owned(),
        LocalApiHostMode::Standalone,
        None,
        LeaseRegistry::new(),
    );
    server.state.write().await.node = Node::Running(server.generation(observer.clone()));
    let mut previous = None;
    for enabled in [true, false] {
        // Advertise enabled with default deny, then disabled with an explicit grant.
        let permission = if enabled {
            (false, None)
        } else {
            let revision = provider
                .set_service_rule(
                    id,
                    DesktopInput,
                    None,
                    ServiceRule {
                        allowed: [observer.status().await.node.node_id].into(),
                        ..Default::default()
                    },
                )
                .await?;
            (true, Some(DigestId::from_bytes(*revision.as_bytes())))
        };
        let declare = |previous| ServiceAction::Declare {
            provider: id,
            service: DesktopInput,
            previous,
            capable: true,
            enabled,
        };
        let old = provider.runtime().policy.apply(declare(previous)).await?;
        observer.sync_services(provider.address()).await?;
        check(&server, &observer, id, Some((old, enabled)), permission).await;

        let removal = observer
            .runtime()
            .policy
            .update_membership(async |node| {
                let mut session = node.begin_management_session();
                let removed = node
                    .manage(&mut session, ManagementAction::RemoveMember(id))
                    .await?;
                Ok(node.management_record(removed.record).await?.unwrap())
            })
            .await?;
        provider
            .runtime()
            .policy
            .update_membership(async |node| {
                node.ingest_management_record(removal.header(), removal.body())
                    .await?;
                Ok(())
            })
            .await?;
        let invitation = observer.issue_precode(now() + 300, Some(1)).await?;
        provider.new_rejoin_attempt(&invitation).await?;
        assert_eq!(
            provider.request_admission(&invitation).await?,
            AdmissionStage::Complete
        );
        assert_eq!(provider.status().await.node.node_id, id);
        check(&server, &observer, id, None, permission).await;

        let fresh = provider.runtime().policy.apply(declare(Some(old))).await?;
        assert_ne!(fresh, old);
        observer.sync_services(provider.address()).await?;
        check(&server, &observer, id, Some((fresh, enabled)), permission).await;
        previous = Some(fresh);
    }
    let read = async || {
        commands::query_remote_acl(&observer)
            .await
            .unwrap()
            .services
            .into_iter()
            .find(|row| {
                row.provider.as_bytes() == id.as_bytes() && row.service == AclService::DesktopInput
            })
            .unwrap()
    };
    let original = read().await;
    let changed = provider
        .set_service_rule(
            id,
            DesktopInput,
            original.saved_revision.map(crate::protocol_types::digest),
            ServiceRule::default(),
        )
        .await?;
    observer.sync_services(provider.address()).await?;
    let node = profile.path().join("node");
    assert!(matches!(
        host_features::call(observer.clone(), &node, original.edit(true)).await,
        Err(Failure(Code::Conflict, _))
    ));
    let fresh = read().await;
    assert_eq!(
        fresh.saved_revision,
        Some(DigestId::from_bytes(*changed.as_bytes()))
    );
    assert!(!fresh.allowed);
    host_features::call(observer.clone(), &node, fresh.edit(true)).await?;
    assert!(read().await.allowed);

    provider.close().await?;
    server.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn desktop_input_replaces_legacy_exceptions_only_for_other_members() {
    use crate::service_policy::{Service::DesktopInput, ServiceRule};

    let profile = tempfile::tempdir().unwrap();
    let (provider, id) = native_fixture(profile.path()).await;
    let local = provider.status().await.node.node_id;
    let peer = commands::key(id).unwrap();
    let legacy = provider
        .set_service_rule(
            local,
            DesktopInput,
            None,
            ServiceRule {
                members: true,
                guests: true,
                denied: [peer].into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    for invalid in [local, p2panda_core::SigningKey::generate().verifying_key()] {
        assert!(
            provider
                .set_desktop_input_permission(invalid, true)
                .await
                .is_err()
        );
    }
    let before = provider.service_rule_status(DesktopInput).await.unwrap();
    assert_eq!(before.revision, Some(legacy));
    assert!(!before.rule.allows_member(peer));

    for allowed in [true, false] {
        provider
            .set_desktop_input_permission(peer, allowed)
            .await
            .unwrap();
        let rule = provider
            .service_rule_status(DesktopInput)
            .await
            .unwrap()
            .rule;
        assert!(rule.members);
        assert!(rule.allowed.is_empty());
        assert_eq!(rule.allows_member(peer), allowed);
        assert_eq!(rule.denied.contains(&peer), !allowed);
        assert!(!rule.guests);
    }
    retire(&provider).await.unwrap();
}

#[tokio::test]
async fn desktop_input_retains_its_master_switch_without_a_host() {
    let profile = tempfile::tempdir().unwrap();
    let dir = profile.path().join("node");
    let node = crate::native_network::NativeNetwork::create(&dir)
        .await
        .unwrap();
    node.close().await;
    std::fs::write(
        dir.join("desktop-input.json"),
        br#"{"enabled":true,"layout":null}"#,
    )
    .unwrap();
    let client = open_ready_fixture(profile.path()).await;
    let features = commands::read_host_features(&client, false, false).await;
    let acl = features.local_acl.unwrap();
    let row = acl
        .services
        .iter()
        .find(|row| row.service == AclService::DesktopInput)
        .unwrap();
    assert_eq!(
        (row.supported, row.enabled, row.active),
        (false, true, Some(false))
    );
    let legacy = client.service_status().await.unwrap();
    let input = legacy["services"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["service"] == "desktop_input")
        .unwrap();
    assert_eq!(input["enabled"], false);
    retire(&client).await.unwrap();
}

#[tokio::test]
async fn unreadable_service_scope_does_not_turn_a_readable_acl_into_all_off() {
    let profile = tempfile::tempdir().unwrap();
    let (native, _) = native_fixture(profile.path()).await;
    let server = LocalApiServer::with_client(
        native.clone(),
        profile.path().to_owned(),
        LocalApiHostMode::Standalone,
        None,
        LeaseRegistry::new(),
    );
    let runtime = native.runtime();
    {
        let node = runtime.node.lock().await;
        let mut services = runtime.services.lock().await;
        services.access_shared(&node).unwrap();
        services.guest = Some(crate::service_policy::GuestInvitation {
            anchor: node.anchor,
            issuer: native.address(),
            provider: native.address(),
            bootstrap: Default::default(),
            record: Vec::new(),
            token: [0; 32],
        });
    }
    assert!(matches!(
        server
            .handle_request(&context(Admin), Request::AclGet)
            .await,
        Response::Error {
            code: Code::Internal,
            ..
        }
    ));
    let features = host_features::read_host_features(&native, true, true).await;
    assert!(features.local_acl.is_none());
    assert!(
        features.remote_acl.is_some(),
        "the signed ledger itself is still readable"
    );
    runtime.services.lock().await.guest = None;
    server.shutdown().await;
}

#[tokio::test]
async fn web_switch_is_supported_only_while_configured() {
    let profile = tempfile::tempdir().unwrap();
    let (native, _) = native_fixture(profile.path()).await;
    let assert_switch = async |configured| {
        let features = commands::read_host_features(&native, false, false).await;
        let acl = features.local_acl.unwrap();
        let web = acl
            .services
            .iter()
            .find(|row| row.service == AclService::Web)
            .unwrap();
        assert_eq!((web.supported, web.enabled), (configured, configured));
    };
    assert_switch(false).await;
    let result =
        commands::set_host_service_enabled(&native, AclService::Web, true, profile.path()).await;
    assert!(matches!(result, Err(Failure(Code::Unsupported, _))));
    native
        .enable_web(vec!["http://127.0.0.1:8080".to_owned()], vec![])
        .await
        .unwrap();
    assert_switch(true).await;
    commands::set_host_service_enabled(&native, AclService::Web, false, profile.path())
        .await
        .unwrap();
    assert_switch(false).await;
    let status = native.service_status().await.unwrap();
    assert!(
        status["declarations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| {
                row["service"] == "web" && row["capable"] == false && row["enabled"] == false
            })
    );
    retire(&native).await.unwrap();
}

#[tokio::test]
async fn foreground_listener_and_lease_end_when_the_cli_drops() {
    let profile = tempfile::tempdir().unwrap();
    let (native, peer) = native_fixture(profile.path()).await;
    let leases = LeaseRegistry::new();
    let server = Arc::new(LocalApiServer::with_client(
        native,
        profile.path().to_owned(),
        LocalApiHostMode::Standalone,
        None,
        leases.clone(),
    ));
    let (mut pipe, task) = connect(server.clone(), |_| Ok(context(Operator)));
    let opened = connect_and_call(
        &mut pipe,
        Request::OpenStream {
            stream: LocalApiStreamSpec::ForwardForeground {
                peer: peer.to_string(),
                bind_addr: "127.0.0.1:0".to_owned(),
                target: "127.0.0.1:8080".to_owned(),
                protocol: "tcp".to_owned(),
            },
        },
    )
    .await
    .unwrap();
    let Response::StreamOpened {
        meta: StreamOpenMeta::Forward { entry },
        ..
    } = opened
    else {
        panic!("forward did not open: {opened:?}");
    };
    assert_eq!(entry.peer, peer);
    assert_eq!(entry.target, "127.0.0.1:8080");
    assert_eq!(entry.protocol, "tcp");
    let address: std::net::SocketAddr = entry.bind_addr.parse().unwrap();
    assert_eq!(address.ip(), Ipv4Addr::LOCALHOST);
    assert_ne!(address.port(), 0);
    assert_eq!(leases.total_lease_count(), 1);
    assert!(tokio::net::TcpListener::bind(address).await.is_err());
    drop(pipe);
    finish(task).await;
    assert_eq!(leases.total_lease_count(), 0);
    assert!(matches!(
        server.handle_request(&context(Operator), Request::ForwardList).await,
        Response::Forwards { entries } if entries.is_empty()
    ));
    assert!(tokio::net::TcpListener::bind(address).await.is_ok());
    server.shutdown().await;
}

#[tokio::test]
async fn secret_frames_wipe_and_rejected_credentials_do_not_enter_diagnostics() {
    const SECRET: &str = "never print this passphrase";
    let profile = tempfile::tempdir().unwrap();
    let server = Arc::new(LocalApiServer::unconfigured(
        profile.path().to_owned(),
        LocalApiHostMode::Standalone,
        None,
        LeaseRegistry::new(),
    ));
    let (mut pipe, task) = connect(server, |_| Ok(context(Admin)));
    let request = Request::RecoveryCardExport {
        passphrase: SECRET.to_owned().into(),
    };
    assert!(!format!("{request:?}").contains(SECRET));
    assert!(!format!("{:?}", RecoveryPassphrase::from(SECRET.to_owned())).contains(SECRET));
    let (mut wire, mut frame) = duplex(4096);
    let envelope = LocalApiEnvelope {
        request_id: 1,
        request: request.clone(),
    };
    write_json_frame_with_timeout(&mut wire, &envelope, WRITE_TIMEOUT)
        .await
        .unwrap();
    let (_, mut payload): (_, Zeroizing<Vec<u8>>) = FrameReader::new()
        .read_zeroizing_frame_with_limit(&mut frame, MAX_FRAME_BYTES)
        .await
        .unwrap();
    assert!(
        payload
            .windows(SECRET.len())
            .any(|bytes| bytes == SECRET.as_bytes())
    );
    payload.as_mut_slice().zeroize();
    assert!(payload.iter().all(|&byte| byte == 0));

    let failure = connect_and_call(&mut pipe, request).await.unwrap();
    assert!(matches!(
        failure,
        Response::Error {
            code: Code::Unconfigured,
            ..
        }
    ));
    assert!(!format!("{failure:?}").contains(SECRET));
    let Response::RedactedLog { text } =
        connect_and_call(&mut pipe, Request::ExportRedactedLog { max_bytes: None })
            .await
            .unwrap()
    else {
        panic!("expected safe diagnostics")
    };
    assert!(text.contains("RecoveryCardExport Unconfigured"));
    assert!(!text.contains(SECRET));
    drop(pipe);
    finish(task).await;
}

async fn stream_event(pipe: &mut DuplexStream) -> LocalApiEvent {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut reader = FrameReader::new();
        loop {
            let (kind, body) = reader.read_raw_frame(pipe).await.unwrap();
            assert_eq!(kind, FrameKind::ControlJson);
            match serde_json::from_slice(&body).unwrap() {
                LocalApiServerMessage::Event {
                    event: LocalApiEvent::Progress { .. },
                } => {}
                LocalApiServerMessage::Event { event } => return event,
                other => panic!("unexpected stream message: {other:?}"),
            }
        }
    })
    .await
    .expect("expected a stream lifecycle event")
}

async fn stream_closed(pipe: &mut DuplexStream, expected_id: u64) -> (Option<Code>, Option<i32>) {
    let LocalApiEvent::StreamClosed {
        stream_id,
        error,
        exit_code,
    } = stream_event(pipe).await
    else {
        panic!("expected stream close");
    };
    assert_eq!(stream_id, expected_id);
    (error, exit_code)
}

#[tokio::test]
async fn closing_a_forward_listener_closes_the_foreground_ipc_stream() {
    let profile = tempfile::tempdir().unwrap();
    let (native, peer) = native_fixture(profile.path()).await;
    let leases = LeaseRegistry::new();
    let server = Arc::new(LocalApiServer::with_client(
        native,
        profile.path().to_owned(),
        LocalApiHostMode::Standalone,
        None,
        leases.clone(),
    ));
    let (mut pipe, task) = connect(server.clone(), |_| Ok(context(Operator)));
    let opened = connect_and_call(
        &mut pipe,
        Request::OpenStream {
            stream: LocalApiStreamSpec::ForwardForeground {
                peer: peer.to_string(),
                bind_addr: "127.0.0.1:0".into(),
                target: "127.0.0.1:80".into(),
                protocol: "tcp".into(),
            },
        },
    )
    .await
    .unwrap();
    let Response::StreamOpened {
        stream_id,
        meta: StreamOpenMeta::Forward { entry },
    } = opened
    else {
        panic!("forward did not open: {opened:?}");
    };
    let address: std::net::SocketAddr = entry.bind_addr.parse().unwrap();
    assert_ne!(address.port(), 0);
    assert!(matches!(
        server
            .handle_request(&context(Operator), Request::ForwardRemove { id: entry.id })
            .await,
        Response::Ok
    ));
    assert_eq!(stream_closed(&mut pipe, stream_id).await, (None, None));
    assert!(tokio::net::TcpListener::bind(address).await.is_ok());
    finish(task).await;
    assert_eq!(leases.total_lease_count(), 0);
    server.shutdown().await;
}

#[tokio::test]
async fn failed_background_forward_reply_rolls_back_the_listener() {
    let profile = tempfile::tempdir().unwrap();
    let (native, peer) = native_fixture(profile.path()).await;
    let server = Arc::new(LocalApiServer::with_client(
        native.clone(),
        profile.path().to_owned(),
        LocalApiHostMode::Standalone,
        None,
        LeaseRegistry::new(),
    ));
    let (mut pipe, task) = connect(server.clone(), |_| Ok(context(Operator)));
    let request = Request::ForwardAddBg {
        peer: peer.to_string(),
        bind_addr: "127.0.0.1:0".into(),
        target: "127.0.0.1:80".into(),
        protocol: "tcp".into(),
    };
    // A successful delivery commits the listener; a broken response does not.
    let response = connect_and_call(&mut pipe, request.clone()).await.unwrap();
    let Response::ForwardAdded { entry } = response else {
        panic!("forward did not open: {response:?}")
    };
    assert!(matches!(
        server
            .handle_request(&context(Operator), Request::ForwardRemove { id: entry.id })
            .await,
        Response::Ok
    ));
    write_json_frame_with_timeout(
        &mut pipe,
        &LocalApiEnvelope {
            request_id: 2,
            request,
        },
        WRITE_TIMEOUT,
    )
    .await
    .unwrap();
    drop(pipe);
    assert!(
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    assert_eq!(
        native.forwarding_status()["listeners"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    server.shutdown().await;
}

#[tokio::test]
async fn charged_uploads_hand_off_at_capacity_and_keep_their_bytes_reserved() {
    use crate::file_transfer::FileSource;
    use crate::spool_file::{SpoolBudget, SpoolFile};
    use streams::{HostFile, Staged};

    // One byte in this fixture stands for one MiB of the production limits.
    static BUDGET: SpoolBudget = SpoolBudget::new(256, 1024);
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let staged = || Staged::from(SpoolFile::create_for_test(dir, &BUDGET).unwrap());
    let upload = |byte| {
        let mut spool = crate::spool_file::UploadSpool::create(dir, &BUDGET).unwrap();
        let data = [byte; 150];
        spool.append(&data).unwrap();
        (spool, receipt(String::new(), &data, "item").sha256)
    };
    let first = upload(1);
    let second = upload(2);
    let received = [
        HostFile::for_receive(dir, 256, &BUDGET).unwrap(),
        HostFile::for_receive(dir, 256, &BUDGET).unwrap(),
    ];
    let mut ordinary = SpoolFile::create_for_test(dir, &BUDGET).unwrap();
    ordinary.append(&[0; 212]).unwrap();

    let mut first = Staged::from(first.0.seal(150, &first.1).unwrap().into_reader());
    let mut second = Staged::from(second.0.seal(150, &second.1).unwrap().into_reader());
    assert_eq!(first.read_at(0, 150).await.unwrap(), vec![1; 150]);
    assert_eq!(second.read_at(0, 150).await.unwrap(), vec![2; 150]);
    let extra = staged();
    assert!(matches!(
        extra.append(Zeroizing::new(vec![0; 257])).await,
        Err(Failure(Code::InvalidArgument, _))
    ));
    assert!(matches!(
        extra.append(Zeroizing::new(vec![0])).await,
        Err(Failure(Code::Busy, _))
    ));
    assert!(matches!(
        HostFile::for_receive(dir, 1, &BUDGET),
        Err(Failure(Code::Busy, _))
    ));
    assert_eq!(first.read_at(100, 50).await.unwrap(), vec![1; 50]);
    drop(first);
    extra.append(Zeroizing::new(vec![0; 150])).await.unwrap();
    drop((second, ordinary, received, extra));
    assert_eq!(std::fs::read_dir(dir).unwrap().count(), 0);
    let _all = (0..4)
        .map(|_| HostFile::for_receive(dir, 256, &BUDGET).unwrap())
        .collect::<Vec<_>>();
}

#[test]
fn receive_source_and_snapshot_have_separate_charges_and_distinct_errors() {
    use crate::spool_file::{SpoolBudget, SpoolFile};
    use streams::{HostFile, stage_receive};

    static BUDGET: SpoolBudget = SpoolBudget::new(4, 8);
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    assert!(matches!(
        HostFile::for_receive(dir, 5, &BUDGET),
        Err(Failure(Code::InvalidArgument, _))
    ));
    let host = HostFile::for_receive(dir, 4, &BUDGET).unwrap();
    std::fs::write(&host.path, b"file").unwrap();
    let expected = receipt("01".repeat(16), b"file", "file");
    let snapshot = |dest: &Path, receipt: &miocube_types::files::FileReceipt, cancel| {
        stage_receive(dest, &host.path, receipt, cancel, &BUDGET)
    };
    let mut other = SpoolFile::create_for_test(dir, &BUDGET).unwrap();
    other.append(b"x").unwrap();
    assert!(matches!(
        snapshot(dir, &expected, CancellationToken::new()),
        Err(Failure(Code::Busy, _))
    ));
    drop(other);

    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(matches!(
        snapshot(dir, &expected, cancelled),
        Err(Failure(Code::Cancelled, _))
    ));
    let mut wrong = expected.clone();
    wrong.size -= 1;
    assert!(matches!(
        snapshot(dir, &wrong, CancellationToken::new()),
        Err(Failure(Code::Conflict, _))
    ));
    wrong = receipt(expected.id.clone(), b"else", "file");
    assert!(matches!(
        snapshot(dir, &wrong, CancellationToken::new()),
        Err(Failure(Code::Conflict, _))
    ));
    assert!(matches!(
        snapshot(&dir.join("missing"), &expected, CancellationToken::new()),
        Err(Failure(Code::Internal, _))
    ));

    let copy = snapshot(dir, &expected, CancellationToken::new()).unwrap();
    #[cfg(unix)]
    assert_eq!(
        std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>(),
        vec![host.path.parent().unwrap().to_owned()],
        "the live download copy must not leave a directory entry"
    );
    assert!(matches!(
        HostFile::for_receive(dir, 1, &BUDGET),
        Err(Failure(Code::Busy, _))
    ));
    drop(host);
    let replacement = HostFile::for_receive(dir, 4, &BUDGET).unwrap();
    assert!(matches!(
        HostFile::for_receive(dir, 1, &BUDGET),
        Err(Failure(Code::Busy, _))
    ));
    drop(copy);
    let last = HostFile::for_receive(dir, 4, &BUDGET).unwrap();
    drop((replacement, last));
    assert_eq!(std::fs::read_dir(dir).unwrap().count(), 0);
}

struct FileHost {
    live: Active,
    download: Vec<u8>,
}

impl LocalApiHostHooks for FileHost {
    fn node(&self) -> LocalApiHostNode {
        LocalApiHostNode::Running(self.live.clone())
    }

    fn lifecycle(self: Arc<Self>, _: &Request) -> LocalApiHostFuture<'_> {
        unreachable!("the fixture only exposes file streams")
    }

    fn set_service(&self, _: crate::service_policy::Service, _: bool) -> LocalApiHostFuture<'_> {
        unreachable!("the fixture only exposes file streams")
    }

    fn files<'a>(&'a self, operation: LocalApiFileOperation<'a>) -> LocalApiHostFuture<'a> {
        Box::pin(async move {
            let LocalApiFileOperation::Abandon(id) = operation else {
                panic!("unexpected file request")
            };
            host_features::abandon_file(&self.live.client, id).unwrap_or_else(Response::from)
        })
    }

    fn stage_cli_receive_into<'a>(
        &'a self,
        task_id: &'a str,
        receipt: &'a miocube_types::files::FileReceipt,
        mut dest: Box<dyn AsyncWrite + Unpin + Send>,
        cancel: CancellationToken,
    ) -> Option<Pin<Box<dyn Future<Output = Result<(), LocalApiError>> + Send + 'a>>> {
        Some(Box::pin(async move {
            assert_eq!(task_id, receipt.id);
            assert!(!cancel.is_cancelled());
            tokio::io::AsyncWriteExt::write_all(&mut dest, &self.download)
                .await
                .unwrap();
            Ok(())
        }))
    }
}

fn receipt(id: String, bytes: &[u8], name: &str) -> miocube_types::files::FileReceipt {
    use sha2::{Digest, Sha256};
    miocube_types::files::FileReceipt {
        id,
        size: bytes.len() as u64,
        sha256: hex::encode(Sha256::digest(bytes)),
        saved_name: name.to_owned(),
    }
}

fn register_file_task(
    tasks: &crate::file_transfer::FileTasks,
    direction: &str,
    receipt: &miocube_types::files::FileReceipt,
    local_path: Option<PathBuf>,
) {
    let mut task = crate::file_transfer::FileTaskStatus::new(
        receipt.id.clone(),
        direction,
        "test-peer".to_owned(),
        receipt.saved_name.clone(),
        receipt.size,
    );
    task.local_path = local_path;
    tasks.begin(task).unwrap();
    tasks.finish(&receipt.id, &Ok(receipt.clone()));
}

#[tokio::test]
async fn managed_upload_source_outlives_ipc_until_the_native_job_releases_it() {
    use crate::{
        file_transfer::FileState,
        native_client::FileReceiveFolder,
        resources::{ResourceConfig, ResourceTable},
        service_policy::{Service, ServiceRule, now},
        spool_file::SpoolBudget,
    };
    use streams::HostFile;
    const SIZE: u64 = 8 << 20;
    static BUDGET: SpoolBudget = SpoolBudget::new(SIZE, SIZE * 2);
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let inbox = dir.join("inbox");
    fs::create_dir(&inbox).unwrap();
    let mut config = ResourceConfig::with_defaults(ResourceTable {
        revision: 1,
        resources: vec![],
    });
    config.business_channel.recovery_ms = 1200;
    let receiver = NativeClient::create_with_resources(
        dir.join("receiver"),
        Ipv4Addr::LOCALHOST,
        config.clone(),
    )
    .await
    .unwrap();
    receiver
        .export_recovery_card_to(dir.join("card"), Some("test-passphrase"))
        .await
        .unwrap();
    receiver.acknowledge_recovery_saved().await.unwrap();
    let invitation = receiver.issue_precode(now() + 300, Some(1)).await.unwrap();
    let sender = Arc::new(
        NativeClient::join_with_resources(
            dir.join("sender"),
            &invitation,
            Ipv4Addr::LOCALHOST,
            config,
        )
        .await
        .unwrap(),
    );
    assert_eq!(
        sender.request_admission(&invitation).await.unwrap(),
        AdmissionStage::Complete
    );
    let peer = receiver.status().await.node.node_id;
    receiver
        .set_service_rule(
            peer,
            Service::Files,
            None,
            ServiceRule {
                allowed: [sender.status().await.node.node_id].into_iter().collect(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    receiver
        .set_file_receive_folder(FileReceiveFolder::ChosenDirectory(inbox.clone()))
        .await
        .unwrap();
    receiver.enable_preferred_files().await.unwrap();
    sender.sync_services(receiver.address()).await.unwrap();
    let mut api = LocalApiServer::new_unconfigured(
        dir.to_owned(),
        LocalApiHostMode::WindowsService,
        None,
        crate::windows_service::LeaseRegistry::new(),
    )
    .with_host_hooks(Arc::new(FileHost {
        live: Active {
            run_id: NodeRunId(rand::random()),
            client: sender.clone(),
            cancel: CancellationToken::new(),
        },
        download: vec![],
    }));
    api.spool_budget = &BUDGET;
    api.set_operator(Some(OPERATOR_SID)).await.unwrap();
    let server = Arc::new(api);
    let reserve = |size| HostFile::for_receive(dir, size, &BUDGET);
    let full = || assert!(matches!(reserve(1), Err(Failure(Code::Busy, _))));
    let wait = async |id: &str| {
        loop {
            let task = sender
                .file_tasks()
                .into_iter()
                .find(|t| t.id == id)
                .unwrap();
            if !task.state.active() {
                return task.state;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(90), async {
        for name in [
            "empty",
            "regular",
            #[cfg(feature = "nat-lab-test-hooks")]
            "resume",
            #[cfg(feature = "nat-lab-test-hooks")]
            "replace",
            #[cfg(feature = "nat-lab-test-hooks")]
            "abandon",
        ] {
            let pause = !matches!(name, "empty" | "regular");
            let bytes = vec![
                0x92;
                if pause {
                    SIZE as usize
                } else if name == "empty" {
                    0
                } else {
                    77_777
                }
            ];
            #[cfg(feature = "nat-lab-test-hooks")]
            if pause {
                receiver.test_cut_file_after(name.to_owned(), 262144, true);
            }
            let (mut pipe, task) = connect(server.clone(), |_| Ok(windows_operator_context()));
            let opened = connect_and_call(
                &mut pipe,
                Request::OpenStream {
                    stream: LocalApiStreamSpec::FileSend {
                        peer: peer.to_string(),
                        relative_name: name.to_owned(),
                        total_bytes: bytes.len() as u64,
                        sha256_hex: receipt(String::new(), &bytes, name).sha256,
                    },
                },
            )
            .await
            .unwrap();
            let Response::StreamOpened {
                stream_id,
                meta: StreamOpenMeta::Upload,
            } = opened
            else {
                panic!("upload did not open: {opened:?}");
            };
            for chunk in bytes.chunks(64 * 1024) {
                let mut frame = vec![local_frame::BinaryChannelKind::LocalApiStream as u8];
                frame.extend_from_slice(chunk);
                local_frame::write_raw_frame(&mut pipe, FrameKind::BinaryPayload, &frame)
                    .await
                    .unwrap();
            }
            let LocalApiEvent::FileUploadStarted {
                stream_id: started,
                task_id,
            } = stream_event(&mut pipe).await
            else {
                panic!("missing task identity")
            };
            assert_eq!(started, stream_id);
            loop {
                if let Some(t) = receiver.file_tasks().into_iter().find(|t| t.id == task_id) {
                    if t.state == FileState::AwaitingApproval {
                        assert!(receiver.approve_file(&task_id).unwrap());
                        break;
                    }
                    if matches!(t.state, FileState::Complete | FileState::Paused) {
                        break;
                    }
                    assert!(!t.state.terminal(), "{t:?}");
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let LocalApiEvent::FileUploadOutcome {
                stream_id: finished,
                task_id: reported,
                outcome,
            } = stream_event(&mut pipe).await
            else {
                panic!("missing upload outcome")
            };
            assert_eq!((finished, &reported), (stream_id, &task_id));
            assert_eq!(stream_closed(&mut pipe, stream_id).await, (None, None));
            drop(pipe);
            finish(task).await;
            if pause {
                assert!(
                    matches!(outcome, LocalApiUploadOutcome::Paused { .. }),
                    "{outcome:?}"
                );
                while receiver
                    .file_tasks()
                    .iter()
                    .any(|t| t.id == task_id && t.state.active())
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                let journal: serde_json::Value = serde_json::from_slice(
                    &fs::read(
                        dir.join("sender/file-tasks-v1")
                            .join(format!("{task_id}.json")),
                    )
                    .unwrap(),
                )
                .unwrap();
                assert!(journal["source"]["path"].is_null());
                let other = reserve(SIZE).unwrap();
                full();
                if name == "abandon" {
                    receiver.clear_file_partial(&task_id).await.unwrap();
                    sender.continue_file(&task_id).await.unwrap();
                    assert_eq!(wait(&task_id).await, FileState::Paused);
                    let status = sender.runtime().files.tasks.status_for(&task_id).unwrap();
                    assert_eq!(
                        status.error,
                        Some(crate::file_transfer::FileError::RestartRequired)
                    );
                    // Confirmation releases the source even before the record is forgotten.
                    let free = reserve(SIZE).unwrap();
                    full();
                    let forget = || Request::FileAbandon {
                        task_id: task_id.clone(),
                    };
                    let (mut control, worker) =
                        connect(server.clone(), |_| Ok(windows_operator_context()));
                    assert!(matches!(
                        connect_and_call(&mut control, forget()).await.unwrap(),
                        Response::Ok
                    ));
                    assert!(matches!(
                        connect_and_call(&mut control, forget()).await.unwrap(),
                        Response::Error {
                            code: Code::NotFound,
                            ..
                        }
                    ));
                    assert!(sender.runtime().files.tasks.status_for(&task_id).is_none());
                    drop((free, control));
                    finish(worker).await;
                } else {
                    let replacement = dir.join("replacement");
                    fs::write(&replacement, vec![0; bytes.len()]).unwrap();
                    sender
                        .continue_file_from_path(&task_id, replacement.clone())
                        .await
                        .unwrap();
                    assert_eq!(wait(&task_id).await, FileState::Paused);
                    full();
                    if name == "replace" {
                        fs::write(&replacement, &bytes).unwrap();
                        sender
                            .continue_file_from_path(&task_id, replacement)
                            .await
                            .unwrap();
                    } else {
                        sender.continue_file(&task_id).await.unwrap();
                    }
                    assert_eq!(wait(&task_id).await, FileState::Complete);
                }
                let released = reserve(SIZE).unwrap();
                full();
                drop((released, other));
            } else {
                let LocalApiUploadOutcome::Completed { receipt: saved } = outcome else {
                    panic!("expected receipt")
                };
                assert_eq!(saved, receipt(task_id, &bytes, name));
            }
            if name != "abandon" {
                assert_eq!(fs::read(inbox.join(name)).unwrap(), bytes);
            }
        }
    })
    .await
    .expect("managed upload stalled");
    drop(server);
    Arc::into_inner(sender).unwrap().close().await.unwrap();
    receiver.close().await.unwrap();
}

#[tokio::test]
async fn managed_downloads_require_a_verified_companion_receipt() {
    let profile = tempfile::tempdir().unwrap();
    let (native, peer) = native_fixture(profile.path()).await;
    let host = Arc::new(FileHost {
        live: Active {
            run_id: NodeRunId(rand::random()),
            client: native.clone(),
            cancel: CancellationToken::new(),
        },
        download: vec![0x92; 67_777],
    });
    // The receipt fits exactly once. A second snapshot would hit Busy.
    static BUDGET: crate::spool_file::SpoolBudget =
        crate::spool_file::SpoolBudget::new(67_777, 67_777);
    let mut server = LocalApiServer::new_unconfigured(
        profile.path().to_owned(),
        LocalApiHostMode::WindowsService,
        None,
        crate::windows_service::LeaseRegistry::new(),
    )
    .with_host_hooks(host.clone());
    server.spool_budget = &BUDGET;
    let server = Arc::new(server);
    server.set_operator(Some(OPERATOR_SID)).await.unwrap();
    let oversized = miocube_types::files::FileReceipt {
        size: 268_435_457,
        ..receipt("ce".repeat(16), b"", "oversized.bin")
    };
    register_file_task(&native.runtime().files.tasks, "receive", &oversized, None);
    for stream in [
        LocalApiStreamSpec::FileSend {
            peer: peer.to_string(),
            relative_name: oversized.saved_name.clone(),
            total_bytes: oversized.size,
            sha256_hex: oversized.sha256.clone(),
        },
        LocalApiStreamSpec::FileRecv {
            task_id: oversized.id.clone(),
        },
    ] {
        let (mut pipe, task) = connect(server.clone(), |_| Ok(windows_operator_context()));
        let response = connect_and_call(&mut pipe, Request::OpenStream { stream })
            .await
            .unwrap();
        assert!(
            matches!(
                response,
                Response::Error {
                    code: Code::InvalidArgument,
                    ..
                }
            ),
            "unexpected oversized stream response: {response:?}"
        );
        finish(task).await;
    }
    let id = "13".repeat(16);
    let expected = receipt(id.clone(), &host.download, "download.bin");
    let runtime = native.runtime();
    // Managed mode must not require or inspect a Session N filesystem path.
    register_file_task(&runtime.files.tasks, "receive", &expected, None);
    let (mut pipe, task) = connect(server.clone(), |_| Ok(windows_operator_context()));
    let opened = connect_and_call(
        &mut pipe,
        Request::OpenStream {
            stream: LocalApiStreamSpec::FileRecv { task_id: id },
        },
    )
    .await
    .unwrap();
    let Response::StreamOpened {
        stream_id,
        meta: StreamOpenMeta::Download { receipt: verified },
    } = opened
    else {
        panic!("download did not open: {opened:?}");
    };
    assert_eq!(verified, expected);
    let mut received = Vec::new();
    let mut reader = FrameReader::new();
    while received.len() < expected.size as usize {
        let (kind, body) = reader.read_raw_frame(&mut pipe).await.unwrap();
        assert_eq!(kind, FrameKind::BinaryPayload);
        assert_eq!(
            body[0],
            local_frame::BinaryChannelKind::LocalApiStream as u8
        );
        received.extend_from_slice(&body[1..]);
    }
    assert_eq!(received, host.download);
    assert_eq!(stream_closed(&mut pipe, stream_id).await, (None, None));
    finish(task).await;

    let id = "a7".repeat(16);
    let mut wrong_receipt = receipt(id.clone(), &host.download, "changed.bin");
    wrong_receipt.sha256 = "0".repeat(64);
    register_file_task(&runtime.files.tasks, "receive", &wrong_receipt, None);
    let (mut pipe, task) = connect(server, |_| Ok(windows_operator_context()));
    assert!(matches!(
        connect_and_call(
            &mut pipe,
            Request::OpenStream {
                stream: LocalApiStreamSpec::FileRecv { task_id: id },
            }
        )
        .await
        .unwrap(),
        Response::Error {
            code: Code::Conflict,
            ..
        }
    ));
    finish(task).await;
    retire(&native).await.unwrap();
}

#[tokio::test]
async fn shutdown_drains_disconnected_lifecycle_work_before_retiring_the_node() {
    let profile = tempfile::tempdir().unwrap();
    let (native, _) = native_fixture(profile.path()).await;
    let server = Arc::new(LocalApiServer::with_client(
        native.clone(),
        profile.path().to_owned(),
        LocalApiHostMode::Standalone,
        None,
        LeaseRegistry::new(),
    ));
    let blocked_write = native.migration.transition.lock().await;
    let (mut pipe, task) = connect(server.clone(), |_| Ok(context(Admin)));
    write_json_frame_with_timeout(
        &mut pipe,
        &LocalApiEnvelope {
            request_id: 1,
            request: Request::SetConfig(ConfigEdit::SetAlias {
                alias: "saved during shutdown".into(),
            }),
        },
        WRITE_TIMEOUT,
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while server.transition.begin().is_ok() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let shutting_down = tokio::spawn({
        let server = server.clone();
        async move { server.shutdown().await }
    });
    server.lifecycle.stop.cancelled().await;
    assert!(!shutting_down.is_finished());
    drop(blocked_write);
    shutting_down.await.unwrap();
    assert!(
        matches!(server.handle_request(&context(Admin), Request::Status).await,
            Response::Status { snapshot } if snapshot.stage == Stage::Down && snapshot.display_name.as_deref() == Some("saved during shutdown")
        )
    );
}

#[tokio::test]
async fn unencodable_invitations_leave_no_grants_after_reopen() -> Result<(), ClientError> {
    use crate::{
        client_invitation::ClientInvitation,
        resources::{Resource, ResourceConfig, ResourceTable, ResourceUse},
        service_policy::{GuestInvitation, Service, ServiceRule, now},
    };
    use LocalApiGuestOutcome::{Issued, Rejected};
    use p2panda_core::Hash;

    let profile = tempfile::tempdir()?;
    let node_dir = profile.path().join("node");
    let bind = Ipv4Addr::LOCALHOST;
    let mut config = ResourceConfig::with_defaults(ResourceTable {
        revision: 2,
        resources: (20001..=20017)
            .map(|port| Resource {
                url: format!("http://127.0.0.1:{port}/"),
                uses: [ResourceUse::DataRelay].into(),
                limitation: "loopback invitation fixture".into(),
            })
            .collect(),
    });
    assert_eq!(config.relay_map(ResourceUse::DataRelay)?.len(), 17);
    let client =
        Arc::new(NativeClient::create_with_resources(&node_dir, bind, config.clone()).await?);
    client.export_recovery_card(Some("test-passphrase")).await?;
    client.acknowledge_recovery_saved().await?;
    let status = client.status().await;
    assert!(status.member_ready());
    let provider = status.node.node_id;
    for service in [Service::Files, Service::Clipboard] {
        client
            .set_service_rule(
                provider,
                service,
                None,
                ServiceRule {
                    guests: true,
                    ..Default::default()
                },
            )
            .await?;
    }
    let serve = |client| {
        LocalApiServer::with_client(
            client,
            profile.path().to_owned(),
            LocalApiHostMode::Standalone,
            None,
            LeaseRegistry::new(),
        )
    };
    let precode_request = || Request::InvitePrecode {
        max_uses: 1,
        ttl_secs: 600,
    };
    let request = |services: &[&str]| Request::InviteGuest {
        alias: Some("  Visiting laptop  ".into()),
        services: services.iter().map(|s| s.to_string()).collect(),
        ttl_secs: 300,
    };
    let server = serve(client.clone());
    let initial = host_features::read_host_features(&client, false, false).await;
    async fn inventory_page(client: &NativeClient) -> ApiResult<PrecodePage> {
        let run_id = NodeRunId([1; 16]);
        let query = PrecodeQuery {
            run_id,
            cursor: None,
        };
        assert!(matches!(
            host_features::list_precodes(client, NodeRunId([2; 16]), query).await,
            Err(Failure(Code::Conflict, _))
        ));
        host_features::list_precodes(client, run_id, query).await
    }
    let before_page = inventory_page(&client).await?;
    assert!(before_page.entries.is_empty());
    let archive =
        host_features::prepare_host_backup(&client, "test-passphrase".to_owned().into()).await?;
    let backup = crate::node_backup::NodeBackup::import_encrypted(&archive, "test-passphrase")?;
    assert_eq!(backup.node.settings.contact.relays.len(), 17);
    assert_eq!(backup.node.identity(), provider);
    assert!(initial.guests.as_ref().unwrap().is_empty());
    assert!(matches!(
        server.handle_request(&context(Operator), precode_request()).await,
        Response::Error { code: Code::Internal, message } if message == "could not issue the precode"
    ));
    let Response::GuestInvitations { outcomes } = server
        .handle_request(&context(Operator), request(&["files"]))
        .await
    else {
        panic!("expected a per-service rejection")
    };
    assert!(matches!(
        outcomes.as_slice(),
        [Rejected { service, code: Code::Internal, message }]
            if service == "files" && message == "could not issue the guest invitation"
    ));
    server.shutdown().await;
    drop(client);

    let reopened = NativeClient::open(&node_dir, bind).await?;
    let after = host_features::read_host_features(&reopened, false, false).await;
    assert_eq!(inventory_page(&reopened).await?, before_page);
    assert_eq!(after.guests, initial.guests);
    config.defaults.resources.truncate(16);
    reopened
        .runtime()
        .node
        .lock()
        .await
        .save_resource_configuration(&config)?;
    reopened.close().await?;

    let client = Arc::new(NativeClient::open(&node_dir, bind).await?);
    let server = serve(client.clone());
    let before = now();
    let Response::Invitation { invitation_text } = server
        .handle_request(&context(Operator), precode_request())
        .await
    else {
        panic!("expected a precode invitation")
    };
    assert!(invitation_text.as_str().starts_with("miocube://invite/"));
    let invitation = ClientInvitation::decode(invitation_text.as_str().as_bytes())?;
    assert_eq!(invitation.bootstrap().relays.len(), 16);
    let token = invitation.precode_bytes()?.unwrap();
    let precode_id = DigestId::from_bytes(*Hash::digest(&token[96..]).as_bytes());
    assert_eq!(client.precode_uses(&invitation).await?, 0);

    let Response::GuestInvitations { outcomes } = server
        .handle_request(&context(Operator), request(&["files"]))
        .await
    else {
        panic!("expected a guest invitation")
    };
    let [Issued(single)] = outcomes.as_slice() else {
        panic!("unexpected results: {outcomes:?}")
    };
    let pending = host_features::read_host_features(&client, false, false).await;
    let guests = pending.guests.unwrap();
    assert_eq!(guests.len(), 1);
    assert_eq!(guests[0].id.to_string(), single.guest_id);
    assert_eq!(guests[0].alias.as_deref(), Some("Visiting laptop"));
    assert_eq!(guests[0].expires_at_unix_ms, single.expires_at_unix_ms);
    assert!(!guests[0].active && !guests[0].ended && guests[0].node.is_none());

    let Response::GuestInvitations { outcomes } = server
        .handle_request(
            &context(Operator),
            request(&["terminal", "files", "files", "notifications", "clipboard"]),
        )
        .await
    else {
        panic!("expected individual results")
    };
    let [
        denied,
        Issued(files),
        duplicate,
        unsupported,
        Issued(clipboard),
    ] = outcomes.as_slice()
    else {
        panic!("unexpected results: {outcomes:?}")
    };
    assert!(
        matches!(denied, Rejected { service, code: Code::PermissionDenied, message }
        if service == "terminal" && message == "guest sharing disabled by effective rule")
    );
    assert!(
        matches!(duplicate, Rejected { service, code: Code::InvalidArgument, message }
        if service == "files" && message.contains("duplicate"))
    );
    assert!(
        matches!(unsupported, Rejected { service, code: Code::InvalidArgument, message }
        if service == "notifications" && message.contains("does not support guest invitations"))
    );
    let issued_at_latest = now();
    assert_ne!(files.guest_id, clipboard.guest_id);
    assert_ne!(single.guest_id, files.guest_id);
    assert_ne!(single.guest_id, clipboard.guest_id);

    // Recipients use direct loopback rather than dialing the relay hints.
    config.replacement = Some(Vec::new());
    let member = NativeClient::join_with_resources(
        profile.path().join("member"),
        &invitation,
        bind,
        config.clone(),
    )
    .await?;
    assert_eq!(
        member.request_admission(&invitation).await?,
        AdmissionStage::Complete
    );
    member.close().await?;

    let mut bindings = Vec::new();
    for (name, issued, service) in [
        ("single", single, Service::Files),
        ("files", files, Service::Files),
        ("clipboard", clipboard, Service::Clipboard),
    ] {
        let text = issued.invitation_text.as_str();
        assert!(text.starts_with("miocube://guest/"));
        let link = GuestInvitation::decode(text.as_bytes())?;
        assert_eq!(link.bootstrap.relays.len(), 16);
        let details = link.details()?;
        assert_eq!(details.service, service);
        assert_eq!(details.provider, provider);
        assert_eq!(link.id().to_string(), issued.guest_id);
        assert_eq!(details.expires * 1000, issued.expires_at_unix_ms);
        assert!((before + 300..=issued_at_latest + 300).contains(&details.expires));
        assert!(!String::from_utf8(link.encode()?)?.contains("Visiting laptop"));

        let guest = NativeClient::join_guest_with_resources(
            profile.path().join(name),
            &link,
            bind,
            config.clone(),
        )
        .await?;
        guest.redeem_guest().await?;
        let node = NodeId::from_bytes(*guest.status().await.node.node_id.as_bytes());
        bindings.push((issued, node));
        guest.close().await?;
    }

    let inventory = host_features::read_host_features(&client, false, false).await;
    let precodes = inventory_page(&client).await?.entries;
    assert_eq!(precodes.len(), 1);
    let code = &precodes[0];
    assert_eq!(code.id, precode_id);
    assert_eq!(code.redeemer, NodeId::from_bytes(*provider.as_bytes()));
    assert!((before + 600..=issued_at_latest + 600).contains(&(code.expires_at_unix_ms / 1000)));
    assert_eq!(code.max_uses, Some(1));
    assert_eq!(code.saved_uses, Some(1));
    assert!(code.count_trusted);
    assert_eq!(code.state, PrecodeState::Exhausted);
    let guests = inventory.guests.unwrap();
    assert_eq!(guests.len(), 3);
    for (issued, node) in bindings {
        let guest = guests
            .iter()
            .find(|g| g.id.to_string() == issued.guest_id)
            .unwrap();
        assert_ne!(guest.id, code.id);
        assert_eq!(guest.service.as_str(), issued.service);
        assert_eq!(guest.alias.as_deref(), Some("Visiting laptop"));
        assert_eq!(guest.expires_at_unix_ms, issued.expires_at_unix_ms);
        assert_eq!(guest.node, Some(node));
        assert!(guest.active && !guest.ended && guest.expires_at_unix_ms > now() * 1000);
    }
    server.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn guest_note_save_failure_revokes_the_new_grant() {
    use crate::service_policy::{Service, ServiceRule};

    let profile = tempfile::tempdir().unwrap();
    let (client, _) = native_fixture(profile.path()).await;
    client
        .set_service_rule(
            client.status().await.node.node_id,
            Service::Files,
            None,
            ServiceRule {
                guests: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let transition = client.migration.transition.lock().await;
    let issued = client
        .issue_service_guest(
            client.address(),
            Service::Files,
            crate::service_policy::now() + 300,
        )
        .await
        .unwrap();
    let dir = client.runtime().node.lock().await.directory.clone();
    let blocked = dir.join(format!("guest-alias-{}.txt", issued.id()));
    fs::create_dir(&blocked).unwrap();
    let result = commands::save_guest_note(&client, issued.id(), "Visiting laptop").await;
    drop(transition);
    assert!(matches!(result, Err(Failure(Code::Internal, message))
        if message == "could not save the inventory note"));
    fs::remove_dir(blocked).unwrap();
    let guests = host_features::list_host_guests(&client).await.unwrap();
    assert_eq!(guests.len(), 1);
    assert!(guests[0].ended);
}

#[tokio::test]
async fn localapi_and_native_snapshots_follow_guest_grants_across_leave_expiry_and_reopen() {
    use crate::{
        client_commands::{Command, dispatch},
        forwarding::Protocol,
        resources::{ResourceConfig, ResourceTable},
        service_policy::{Service, ServiceRule, now},
    };

    // Control redemption explicitly so the first status observes the pending grant.
    async fn serve(path: &Path, client: &Arc<NativeClient>) -> LocalApiServer {
        let server = LocalApiServer::unconfigured(
            path.to_owned(),
            LocalApiHostMode::Standalone,
            None,
            LeaseRegistry::new(),
        );
        server.state.write().await.node = Node::Running(server.generation(client.clone()));
        server
    }

    async fn check(server: &LocalApiServer, client: &NativeClient, expected: Option<GuestPhase>) {
        let Response::Status { snapshot } = server
            .handle_request(&context(Admin), Request::Status)
            .await
        else {
            panic!("expected LocalAPI status");
        };
        let status = Box::pin(dispatch(client, Command::Status)).await.unwrap();
        let state = Box::pin(dispatch(client, Command::StateSnapshot))
            .await
            .unwrap();
        assert_eq!(state["status"], status);
        assert_eq!(status["node"], snapshot.node_id.unwrap().to_string());
        assert_eq!(snapshot.guest_phase, expected);
        if let Some(phase) = expected {
            assert_eq!(snapshot.stage, Stage::Running);
            assert!(snapshot.pending_actions.is_empty());
            if phase != GuestPhase::Active {
                assert!(snapshot.active_services.is_empty());
            }
            assert_eq!(status["stage"], format!("Guest{phase:?}"));
            assert_eq!(status["guest"]["stage"], status["stage"]);
            assert_eq!(status["guest"]["scope"]["service"], "tcp_forward");
            assert_eq!(status["automatic_retry"], phase == GuestPhase::Pending);
            assert_eq!(status["members"], serde_json::json!([]));
        } else {
            assert_eq!(status["admission_attempt"]["progress"], "Delivered");
            assert_eq!(snapshot.stage, Stage::WaitingApproval);
            assert_eq!(
                snapshot.pending_actions,
                [LocalApiPendingAction::AdmissionApproval]
            );
            assert_eq!(status["stage"], "AwaitingApproval");
            assert!(status.get("guest").is_none());
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let config = ResourceConfig::with_defaults(ResourceTable {
        revision: 2,
        resources: vec![],
    });
    let issuer = NativeClient::create_with_resources(
        dir.path().join("issuer"),
        Ipv4Addr::LOCALHOST,
        config.clone(),
    )
    .await
    .unwrap();
    let card = issuer
        .render_recovery_paper(crate::recovery_card::PlaintextPaperConfirmation::Confirmed)
        .await
        .unwrap();
    crate::native_files::write_private(&dir.path().join("card"), card.as_bytes()).unwrap();
    issuer.mark_recovery_exported().await.unwrap();
    issuer.acknowledge_recovery_saved().await.unwrap();
    let target = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    issuer
        .enable_forwarding(Protocol::Tcp, vec![target.local_addr().unwrap()])
        .await
        .unwrap();
    issuer
        .set_service_rule(
            issuer.status().await.node.node_id,
            Service::TcpForward,
            None,
            ServiceRule {
                guests: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let exercise = async |name: &str, initial: GuestPhase, terminal: GuestPhase| {
        use std::time::{SystemTime, UNIX_EPOCH};
        use tokio::time::{Instant, timeout, timeout_at};

        let path = dir.path().join(name);
        let expires = now() + 15;
        let invitation = issuer
            .issue_service_guest(issuer.address(), Service::TcpForward, expires)
            .await
            .unwrap();
        let guest = Arc::new(
            NativeClient::join_guest_with_resources(
                &path,
                &invitation,
                Ipv4Addr::LOCALHOST,
                config.clone(),
            )
            .await
            .unwrap(),
        );
        let server = serve(&path, &guest).await;
        check(&server, &guest, Some(GuestPhase::Pending)).await;
        if initial == GuestPhase::Active {
            timeout(Duration::from_secs(15), guest.redeem_guest())
                .await
                .unwrap()
                .unwrap();
            check(&server, &guest, Some(initial)).await;

            let policy = guest
                .service_rule_status(Service::TcpForward)
                .await
                .unwrap();
            assert_eq!(policy.provider, invitation.details().unwrap().provider);
            assert!(policy.rule.guests);
            assert!(guest.service_rule_status(Service::Files).await.is_err());
            for service in [Service::TcpForward, Service::Files] {
                assert!(
                    guest
                        .set_local_service_peer_rule(service, policy.provider, true)
                        .await
                        .is_err()
                );
            }
        }

        if terminal == GuestPhase::Ended {
            for (tier, confirm, expected) in [
                (Operator, true, Code::PermissionDenied),
                (Admin, false, Code::ConfirmationRequired),
            ] {
                let response = server
                    .handle_request(&context(tier), Request::LeaveNetwork { confirm })
                    .await;
                assert!(matches!(response, Response::Error { code, .. } if code == expected));
                check(&server, &guest, Some(GuestPhase::Active)).await;
            }
        }

        let before = guest.state_snapshot().await.unwrap();
        let status = before.guest.as_ref().unwrap();
        assert_eq!(status.phase, initial);
        assert_eq!(status.scope.expires, expires);
        let two_ticks = Duration::from_secs(2);
        let after = {
            let mut next = Box::pin(guest.observe_state(before.cursor));
            assert!(futures_util::poll!(&mut next).is_pending());
            let deadline = Instant::now()
                + (UNIX_EPOCH + Duration::from_secs(expires))
                    .duration_since(SystemTime::now())
                    .expect("guest expired before observation");
            let until = if terminal == GuestPhase::Ended {
                let response = timeout_at(
                    deadline,
                    server.handle_request(&context(Admin), Request::LeaveNetwork { confirm: true }),
                )
                .await
                .unwrap();
                let Response::GuestEnded(receipt) = response else {
                    panic!("expected guest departure, got {response:?}");
                };
                assert!(receipt.ended_locally);
                assert_eq!(
                    receipt.delivery,
                    [GuestDepartureDelivery {
                        target: GuestDepartureTarget::IssuerAndProvider,
                        node: crate::protocol_types::node_id(issuer.address().id),
                        saved: true,
                    }]
                );
                deadline
            } else {
                deadline + two_ticks
            };
            // No status reads or writes to drive an idle expiry.
            let after = timeout_at(until, next).await.unwrap().unwrap();
            assert!(Instant::now() <= until, "{name} observation arrived late");
            assert_eq!(now() >= expires, terminal == GuestPhase::Expired);
            assert_eq!(after.cursor, before.cursor.wrapping_add(1));
            assert_eq!(after.guest.as_ref().unwrap().phase, terminal);
            assert_eq!(after.device_operations["operations"], serde_json::json!([]));

            // Keep the same waiter across quiet ticks, the original deadline
            // of a locally ended grant, and shutdown of this generation.
            let mut quiet = Box::pin(guest.observe_state(after.cursor));
            let quiet_until = deadline.max(Instant::now()) + two_ticks;
            assert!(timeout_at(quiet_until, &mut quiet).await.is_err());
            check(&server, &guest, Some(terminal)).await;
            assert!(futures_util::poll!(&mut quiet).is_pending());
            server.shutdown().await;
            let Err(closed) = timeout(two_ticks, quiet).await.unwrap() else {
                panic!("{name} published another snapshot on shutdown");
            };
            assert_eq!(closed.to_string(), "client closed");
            after
        };
        drop(guest);

        let reopened = Arc::new(
            NativeClient::open(&path, Ipv4Addr::LOCALHOST)
                .await
                .unwrap(),
        );
        let server = serve(&path, &reopened).await;
        let fresh = reopened.state_snapshot().await.unwrap();
        assert_ne!(fresh.cursor, after.cursor);
        assert_eq!(fresh.status.node.node_id, before.status.node.node_id);
        assert_eq!(fresh.guest.unwrap().phase, terminal);
        check(&server, &reopened, Some(terminal)).await;
        server.shutdown().await;
        if initial == GuestPhase::Active && terminal == GuestPhase::Expired {
            // A replacement copy must still show the expired guest grant
            // rather than waiting to restore authorization or retrying redemption.
            drop(reopened);
            let copy = dir.path().join("expired-replacement");
            crate::native_network::NativeNetwork::open(&path)
                .await
                .unwrap()
                .create_backup(&copy)
                .await
                .unwrap();
            let replacement = Arc::new(
                NativeClient::open(&copy, Ipv4Addr::LOCALHOST)
                    .await
                    .unwrap(),
            );
            let server = LocalApiServer::with_client(
                replacement.clone(),
                copy,
                LocalApiHostMode::Standalone,
                None,
                LeaseRegistry::new(),
            );
            assert!(!replacement.status().await.replacement_ready);
            check(&server, &replacement, Some(GuestPhase::Expired)).await;
            server.shutdown().await;
        }
    };
    {
        use GuestPhase::{Active, Ended, Expired, Pending};
        tokio::join!(
            Box::pin(exercise("pending", Pending, Expired)),
            Box::pin(exercise("active", Active, Expired)),
            Box::pin(exercise("guest", Active, Ended)),
        );
    }

    let path = dir.path().join("applicant");
    let invitation = issuer.invitation().await.unwrap();
    let applicant = Arc::new(
        NativeClient::join_with_resources(&path, &invitation, Ipv4Addr::LOCALHOST, config)
            .await
            .unwrap(),
    );
    let server = serve(&path, &applicant).await;
    let Response::Status { snapshot } = server
        .handle_request(&context(Admin), Request::Status)
        .await
    else {
        panic!("expected undelivered application status");
    };
    assert_eq!(snapshot.stage, Stage::Contacting);
    assert!(snapshot.pending_actions.is_empty());
    assert_eq!(
        applicant.request_admission(&invitation).await.unwrap(),
        AdmissionStage::AwaitingApproval
    );
    check(&server, &applicant, None).await;
    server.shutdown().await;
    drop(applicant);
    issuer.close().await.unwrap();

    // A later contact timeout cannot undo the original delivery receipt.
    let reopened = Arc::new(
        NativeClient::open(&path, Ipv4Addr::LOCALHOST)
            .await
            .unwrap(),
    );
    let server = serve(&path, &reopened).await;
    check(&server, &reopened, None).await;
    // Keep the address bound but silent so a closed port cannot fail the retry early.
    let silent = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let mut retry = invitation;
    retry.address =
        iroh::EndpointAddr::new(retry.address.id).with_ip_addr(silent.local_addr().unwrap());
    tokio::time::timeout(
        Duration::from_millis(100),
        reopened.request_admission(&retry),
    )
    .await
    .expect_err("the retry should hit its deadline");
    check(&server, &reopened, None).await;
    server.shutdown().await;
}

#[tokio::test]
async fn admin_can_reconfirm_only_the_saved_rotation_after_reopen() {
    async fn rotation(pipe: &mut DuplexStream) -> LocalApiRotationProgressDto {
        let Response::AdminAction {
            result:
                LocalApiAdminResult::RotationStatus {
                    progress: Some(progress),
                },
        } = connect_and_call(
            pipe,
            Request::AdminAction {
                action: LocalApiAdminAction::RotationStatus,
            },
        )
        .await
        .unwrap()
        else {
            panic!("expected saved rotation progress");
        };
        progress
    }

    let profile = tempfile::tempdir().unwrap();
    // The test member is retained but offline, so it cannot race the assertions
    // by sending the last saved receipt. Native integration exercises delivery.
    let (native, peer) = native_fixture(profile.path()).await;
    let server = Arc::new(LocalApiServer::with_client(
        native,
        profile.path().to_owned(),
        LocalApiHostMode::Standalone,
        None,
        LeaseRegistry::new(),
    ));
    let (mut owner, task) = connect(server.clone(), |_| Ok(context(Admin)));
    let trigger = Request::AdminAction {
        action: LocalApiAdminAction::RotationTrigger,
    };
    let confirm = |id| Request::AdminAction {
        action: LocalApiAdminAction::RotationConfirm { id },
    };
    assert!(matches!(
        connect_and_call(&mut owner, trigger.clone()).await.unwrap(),
        Response::Ok
    ));
    let before = rotation(&mut owner).await;
    assert_eq!(
        before.pending_peers,
        vec![VerifyingKeyId::from_bytes(*peer.as_bytes())]
    );
    assert_eq!(before.confirmation, LocalApiRotationConfirmation::Confirmed);
    for cmd in [Request::Down, Request::Up] {
        assert!(matches!(
            connect_and_call(&mut owner, cmd).await.unwrap(),
            Response::Ok
        ));
    }
    let reopened = rotation(&mut owner).await;
    assert_eq!(reopened.id, before.id);
    assert_eq!(reopened.pending_peers, before.pending_peers);
    assert_eq!(
        reopened.confirmation,
        LocalApiRotationConfirmation::Required
    );

    let (mut delegated, delegated_task) = connect(server.clone(), |_| Ok(context(Operator)));
    assert!(matches!(
        connect_and_call(&mut delegated, confirm(before.id))
            .await
            .unwrap(),
        Response::Error {
            code: Code::PermissionDenied,
            ..
        }
    ));
    let mut stale_id = before.id;
    stale_id[0] ^= 0xff;
    assert!(matches!(
        connect_and_call(&mut owner, confirm(stale_id))
            .await
            .unwrap(),
        Response::Error {
            code: Code::Conflict,
            ..
        }
    ));
    assert!(matches!(
        connect_and_call(&mut owner, trigger).await.unwrap(),
        Response::Error { .. }
    ));
    assert_eq!(
        rotation(&mut owner).await.confirmation,
        LocalApiRotationConfirmation::Required
    );
    assert!(matches!(
        connect_and_call(&mut owner, confirm(before.id))
            .await
            .unwrap(),
        Response::Ok
    ));
    let confirmed = rotation(&mut owner).await;
    assert_eq!(confirmed.id, before.id);
    assert_eq!(confirmed.pending_peers, before.pending_peers);
    assert_eq!(
        confirmed.confirmation,
        LocalApiRotationConfirmation::Confirmed
    );

    drop((owner, delegated));
    finish(task).await;
    finish(delegated_task).await;
    server.shutdown().await;
}

#[tokio::test]
async fn host_features_share_serve_and_forward_state_with_local_api() -> ApiResult<()> {
    let profile = tempfile::tempdir().unwrap();
    let (native, peer) = native_fixture(profile.path()).await;
    let node_dir = profile.path().join("node");
    let server = Arc::new(LocalApiServer::with_client(
        native.clone(),
        profile.path().to_owned(),
        LocalApiHostMode::Standalone,
        None,
        LeaseRegistry::new(),
    ));
    let (mut pipe, task) = connect(server.clone(), |_| Ok(context(Operator)));

    let acl = host_features::read_host_features(&native, true, false)
        .await
        .local_acl
        .unwrap();
    assert_eq!(acl.services.len(), 9);
    assert_eq!(acl.provider.as_bytes(), native.address().id.as_bytes());

    let target = "127.0.0.1:8080".to_owned();
    assert!(matches!(
        host_features::call(
            native.clone(),
            &node_dir,
            UserControlRequest::AddServeRule {
                target: "0.0.0.0:8080".into(),
                label: None,
                allowed_peers: vec![],
            }
        )
        .await,
        Err(Failure(Code::InvalidArgument, _))
    ));
    assert!(matches!(
        host_features::call(
            native.clone(),
            &node_dir,
            UserControlRequest::AddServeRule {
                target: target.clone(),
                label: Some("example".into()),
                allowed_peers: vec![peer],
            }
        )
        .await?,
        UserControlResponse::Ok
    ));
    let state = host_features::read_host_features(&native, true, false).await;
    let [rule] = state.serve_rules.as_deref().unwrap() else {
        panic!("expected exactly one serve rule");
    };
    assert!(rule.enabled);
    assert_eq!(rule.allowed_peers, vec![peer]);
    assert!(matches!(
        host_features::call(
            native.clone(),
            &node_dir,
            UserControlRequest::SetServeRuleEnabled {
                id: rule.id.clone(),
                enabled: false,
            }
        )
        .await?,
        UserControlResponse::Ok
    ));
    let state = host_features::read_host_features(&native, true, false).await;
    assert!(!state.serve_rules.unwrap()[0].enabled);
    // The disabled row retains its independent protocol switch.
    assert!(matches!(
        connect_and_call(&mut pipe, Request::ServeList).await.unwrap(),
        Response::Serve { entries } if entries[0].target == target
            && entries[0].allowed_peers == vec![peer]
            && !entries[0].enabled && entries[0].master_enabled == rule.master_enabled
    ));
    host_features::call(
        native.clone(),
        &node_dir,
        UserControlRequest::RemoveServeRule {
            id: rule.id.clone(),
        },
    )
    .await?;
    assert!(matches!(
        connect_and_call(&mut pipe, Request::ServeList).await.unwrap(),
        Response::Serve { entries } if entries.is_empty()
    ));

    let UserControlResponse::ForwardStarted { entry } = host_features::call(
        native.clone(),
        &node_dir,
        UserControlRequest::StartForward {
            peer,
            bind_addr: "127.0.0.1:0".into(),
            target,
            protocol: ForwardProtocol::Tcp,
        },
    )
    .await?
    else {
        panic!("expected a bound background listener");
    };
    assert!(
        tokio::net::TcpListener::bind(&entry.bind_addr)
            .await
            .is_err()
    );
    assert!(matches!(
        connect_and_call(&mut pipe, Request::ForwardList).await.unwrap(),
        Response::Forwards { entries } if entries == vec![entry.clone()]
    ));
    host_features::call(
        native.clone(),
        &node_dir,
        UserControlRequest::StopForward {
            id: entry.id.clone(),
        },
    )
    .await?;
    assert!(
        tokio::net::TcpListener::bind(&entry.bind_addr)
            .await
            .is_ok()
    );
    drop(pipe);
    finish(task).await;
    server.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn recovery_verify_resolves_a_user_file_and_returns_only_its_network() {
    use crate::recovery_card::{PlaintextPaperConfirmation, RecoveryCard};

    let profile = tempfile::tempdir().unwrap();
    let card = RecoveryCard::new(
        [27; 32],
        p2panda_core::Hash::digest(b"test recovery Create"),
    );
    let text = card.export_paper(PlaintextPaperConfirmation::Confirmed);
    let path = profile.path().join("paper-card");
    std::fs::write(&path, text.as_bytes()).unwrap();
    let payload = read_recovery_card_file(path.clone()).await.unwrap();
    let verified = verify_recovery_card(payload, None).await.unwrap();
    assert_eq!(verified, network_id(card.anchor()));

    // A pasted path must never be treated as permission to open a file.
    let pasted = path.to_str().unwrap().to_owned().into();
    let error = verify_recovery_card(pasted, None).await.unwrap_err();
    assert_eq!(error.to_string(), "invalid recovery card or passphrase");
    assert!(
        serde_json::from_str::<Request>(r#"{"op":"recovery_card_verify","card_text":"test"}"#)
            .is_err()
    );
}

#[tokio::test]
async fn port_mapping_set_config_persists_hot_reconfigures_and_reports_in_status() {
    use miocube_types::host_ipc::PortMappingConfigDto;

    let profile = tempfile::tempdir().unwrap();
    let server = Arc::new(LocalApiServer::unconfigured(
        profile.path().to_path_buf(),
        LocalApiHostMode::UnixDaemon,
        None,
        LeaseRegistry::new(),
    ));
    let (mut admin, admin_task) = connect(server.clone(), |_| Ok(context(Admin)));
    assert!(matches!(
        connect_and_call(
            &mut admin,
            Request::Init {
                alias: Some("PM Node".into()),
            }
        )
        .await
        .unwrap(),
        Response::Ok
    ));

    // Initial default has all three protocols enabled in Status.
    let initial = status(&mut admin, Stage::Running).await;
    assert_eq!(
        initial.port_mapping.as_ref().map(|pm| pm.config),
        Some(PortMappingConfigDto {
            upnp: true,
            pcp: true,
            nat_pmp: true,
        })
    );

    // ReadOnly callers cannot mutate port mapping settings.
    let (mut readonly, ro_task) = connect(server.clone(), |_| Ok(context(ReadOnly)));
    let denied = connect_and_call(
        &mut readonly,
        Request::SetConfig(ConfigEdit::SetPortMapping {
            upnp: Some(false),
            pcp: None,
            nat_pmp: None,
        }),
    )
    .await
    .unwrap();
    assert!(matches!(
        denied,
        Response::Error {
            code: Code::PermissionDenied,
            ..
        }
    ));
    drop(readonly);
    finish(ro_task).await;

    // Empty patch is rejected as InvalidArgument.
    let invalid = connect_and_call(
        &mut admin,
        Request::SetConfig(ConfigEdit::SetPortMapping {
            upnp: None,
            pcp: None,
            nat_pmp: None,
        }),
    )
    .await
    .unwrap();
    assert!(matches!(
        invalid,
        Response::Error {
            code: Code::InvalidArgument,
            ..
        }
    ));

    // Operator can patch individual protocols; omitted protocols keep their values.
    let (mut operator, op_task) = connect(server.clone(), |_| Ok(context(Operator)));
    assert!(matches!(
        connect_and_call(
            &mut operator,
            Request::SetConfig(ConfigEdit::SetPortMapping {
                upnp: Some(false),
                pcp: None,
                nat_pmp: Some(false),
            })
        )
        .await
        .unwrap(),
        Response::Ok
    ));
    let updated = status(&mut operator, Stage::Running).await;
    assert_eq!(
        updated.port_mapping.as_ref().map(|pm| pm.config),
        Some(PortMappingConfigDto {
            upnp: false,
            pcp: true,
            nat_pmp: false,
        })
    );

    // Persists across Down -> Up restart.
    assert!(matches!(
        connect_and_call(&mut operator, Request::Down)
            .await
            .unwrap(),
        Response::Ok
    ));
    let down = status(&mut operator, Stage::Down).await;
    assert!(down.port_mapping.is_none());
    assert!(matches!(
        connect_and_call(&mut operator, Request::Up).await.unwrap(),
        Response::Ok
    ));
    let reopened = status(&mut operator, Stage::Running).await;
    assert_eq!(
        reopened.port_mapping.as_ref().map(|pm| pm.config),
        Some(PortMappingConfigDto {
            upnp: false,
            pcp: true,
            nat_pmp: false,
        })
    );

    drop(operator);
    finish(op_task).await;
    drop(admin);
    finish(admin_task).await;
    server.shutdown().await;
}

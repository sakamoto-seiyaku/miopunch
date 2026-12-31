use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, SystemTime},
};

use miocube_types::clipboard::{ClipboardCapability, ClipboardStatus, Format};
#[cfg(feature = "host-runtime")]
use miocube_types::{host_ipc::ThroughputObservation, links::MemberPathKind};

#[cfg(feature = "host-runtime")]
use miocube_native::desktop_input as input_values;
#[cfg(not(feature = "host-runtime"))]
use miocube_types::desktop_input as input_values;

#[cfg(feature = "host-runtime")]
use miocube_native::{
    file_transfer::{FileError, FileState, FileTaskStatus},
    native_client::{
        FileShareItem, FileShareItemOutcome, FileShareStatus, LinkThroughputFailure,
        LinkThroughputMode, LinkThroughputResult, LinkThroughputSample, LinkThroughputStopReason,
        MemberAcquisition, MemberLink, MemberLinkPath, MemberLinkSession, MemberLinks,
        MemberPathQuality, MemberPing, MemberPingFailure, MemberPingStage,
    },
};
use nsh_core::{
    ApproxTextEngine, Core, EventKind, EventPayload, MountItem, Points, Size, time::Clock,
};
use tokio::sync::mpsc::UnboundedReceiver;

use super::*;

pub(crate) fn with_local_member(mut snapshot: Snapshot) -> Snapshot {
    if !snapshot.devices.iter().any(|device| device.own) {
        snapshot.devices.push(node::Device {
            id: "local-fixture".into(),
            display_name: Some("Local fixture".into()),
            own: true,
            administrator: false,
        });
    }
    snapshot
}

fn clipboard_capability() -> ClipboardCapability {
    ClipboardCapability {
        backend: "windows".into(),
        read: true,
        write: true,
        reason: None,
        formats: vec!["text/plain".into()],
        max_text_bytes: 1024 * 1024,
    }
}

#[component]
fn ReadyDuringRefresh() -> impl IntoElement {
    let stage = Snapshot {
        stage: Stage::Ready,
        devices: vec![
            node::Device {
                id: "local-device".into(),
                display_name: Some("Local device".into()),
                own: true,
                administrator: true,
            },
            node::Device {
                id: "remote-device".into(),
                display_name: Some("Original peer".into()),
                own: false,
                administrator: false,
            },
        ],
        requests: vec![node::PendingRequest {
            applicant: "pending-device".into(),
            id: "pending-request".into(),
            display_name: None,
        }],
        administrator: true,
        holds_genesis: true,
        message: "Initial status".into(),
        ..Default::default()
    };
    static WORKER: OnceLock<Worker> = OnceLock::new();
    let ui = Ui::new(
        WORKER.get_or_init(|| Worker {
            sender: tokio::sync::mpsc::unbounded_channel().0,
            state: Arc::new(Mutex::new(Snapshot::default())),
            #[cfg(all(windows, feature = "host-runtime"))]
            active_client: Default::default(),
        }),
        stage,
    );
    ui.developer_debug.set(true);
    element::set_interval(Duration::from_secs(2), move || {
        let mut next = ui.state.get_untracked();
        if next.message == "Initial status" {
            next.message = "Updated status".into();
        } else if next.devices.len() == 2 {
            next.devices[1].display_name = Some("Renamed peer".into());
            next.devices.push(node::Device {
                id: "another-device".into(),
                display_name: Some("New peer".into()),
                own: false,
                administrator: false,
            });
        }
        ui.apply_snapshot(next);
    });
    view()
        .flex_col()
        .flex_1()
        .min_h(px(0.0))
        .child(ui.screen_region())
        .child(text(move || ui.state.with(|state| state.message.clone())))
}

fn mount_parents(items: &[MountItem]) -> BTreeMap<u32, u32> {
    items
        .iter()
        .filter_map(|item| match item {
            MountItem::Insert { parent, child, .. } => Some((*child, *parent)),
            _ => None,
        })
        .collect()
}

pub(crate) fn find_all_press_nodes(items: &[MountItem], label: &str) -> Vec<u32> {
    let parents = mount_parents(items);
    let mut nodes = Vec::new();
    for item in items {
        let MountItem::Text { id, text, .. } = item else {
            continue;
        };
        if text.text != label {
            continue;
        }
        if let Some(press) = std::iter::successors(Some(*id), |node| parents.get(node).copied())
            .find(|node| {
                items.iter().any(|candidate| {
                    matches!(candidate, MountItem::Events { id, events } if id == node && events.contains(EventKind::Press))
                })
            })
            && !nodes.contains(&press)
        {
            nodes.push(press);
        }
    }
    nodes
}

pub(crate) fn find_press_node(items: &[MountItem], label: &str) -> u32 {
    find_all_press_nodes(items, label)
        .into_iter()
        .next()
        .unwrap_or_else(|| panic!("original press node for {label}"))
}

pub(crate) fn find_accessible_view(items: &[MountItem], label: &str) -> u32 {
    items
        .iter()
        .find_map(|item| match item {
            MountItem::ViewProps { id, props, .. }
                if props.accessibility.label.as_deref() == Some(label) =>
            {
                Some(*id)
            }
            MountItem::AccessibilityLabel {
                id,
                label: Some(name),
            } if name.as_ref() == label => Some(*id),
            _ => None,
        })
        .unwrap_or_else(|| panic!("view labeled {label}"))
}

pub(crate) fn find_input_config<'a>(items: &'a [MountItem], label: &str) -> (u32, &'a nsh_core::InputConfig) {
    let node = find_accessible_view(items, label);
    items
        .iter()
        .find_map(|item| match item {
            MountItem::Input { id, config } if *id == node => Some((*id, config.as_ref())),
            _ => None,
        })
        .unwrap_or_else(|| panic!("input config for {label}"))
}

#[cfg(feature = "host-runtime")]
mod provider_acl {
    use super::*;
    use miocube_types::{
        VerifyingKeyId,
        host_ipc::{
            HostControl, HostControlCall, UserControlRequest as Request,
            UserControlResponse as Response,
        },
        virtual_network::{
            VirtualIpRuleDto, VirtualNetworkAclSnapshotDto, VirtualNetworkPoolDto,
            VirtualNetworkProto, VirtualNetworkRuleEffect, VirtualNetworkRuntimeDto,
            VirtualNetworkSelectorDto, VirtualNetworkStatusDto, VpnAuthorizationState,
        },
    };
    use node::backend::{NodeBackend, VirtualNetworkRead, apply_virtual_network_read};

    const LOCAL: VerifyingKeyId = VerifyingKeyId::from_bytes([1; 32]);
    const NAS: VerifyingKeyId = VerifyingKeyId::from_bytes([2; 32]);
    const LAPTOP: VerifyingKeyId = VerifyingKeyId::from_bytes([3; 32]);

    fn tcp(port: u16) -> VirtualNetworkSelectorDto {
        VirtualNetworkSelectorDto {
            proto: Some(VirtualNetworkProto::Tcp),
            port_start: Some(port),
            port_end: Some(port),
        }
    }

    fn member(remote_writer: bool) -> Snapshot {
        Snapshot {
            stage: Stage::Ready,
            devices: [(LOCAL, "Local"), (NAS, "NAS"), (LAPTOP, "Laptop")]
                .map(|(id, name)| node::Device {
                    id: id.to_string(),
                    display_name: Some(name.into()),
                    own: id == LOCAL,
                    administrator: id == LOCAL && remote_writer,
                })
                .into(),
            administrator: remote_writer,
            virtual_network: Some(VirtualNetworkStatusDto {
                supported: true,
                unsupported_reason: None,
                enabled: true,
                running: true,
                interface_name: None,
                mtu: 1280,
                pool: VirtualNetworkPoolDto {
                    ipv4_cidr: "100.64.0.0/10".into(),
                    ipv6_ula_cidr: "fd12:3456:789a::/48".into(),
                    is_custom: false,
                },
                local_ipv4: None,
                local_ipv6: None,
                local_conflict_unresolved: false,
                local_conflicts: Default::default(),
                peers: vec![],
                routes: vec![],
                local_physical_subnets: vec![],
                active_conntrack_flows: 0,
                active_snat_flows: 0,
                can_edit_pool: false,
                can_manage_routes: false,
                guarantees_physical_precedence: false,
                overlay_probe_state: Default::default(),
                pool_overlay_warnings: vec![],
                can_manage_local: true,
                can_manage_pool: false,
                can_approve_routes: false,
                can_edit_remote_acl: remote_writer,
            }),
            ..Default::default()
        }
    }

    fn refresh_vpn(
        snapshot: &mut Snapshot,
        enabled: bool,
        authorization_state: VpnAuthorizationState,
    ) {
        let mut status = snapshot.virtual_network.clone().unwrap();
        status.enabled = enabled;
        status.running = enabled && authorization_state != VpnAuthorizationState::Revoked;
        apply_virtual_network_read(
            snapshot,
            Some(VirtualNetworkRead {
                #[cfg(target_os = "android")]
                wifi_selection: None,
                provider: None,
                runtime: Some(VirtualNetworkRuntimeDto {
                    authorization_state,
                    running: status.running,
                    ..Default::default()
                }),
                status: Ok(status),
                acl: Ok(VirtualNetworkAclSnapshotDto {
                    provider: LOCAL,
                    virtual_ip_rules: Vec::new(),
                    subnet_rules: Vec::new(),
                }),
            }),
        )
        .unwrap();
    }

    #[test]
    fn vpn_revocation_clears_the_enable_confirmation_even_with_enabled_preference() {
        let mut snapshot = member(false);
        snapshot.message = "已启用虚拟组网。".into();
        refresh_vpn(&mut snapshot, true, VpnAuthorizationState::Revoked);
        assert!(snapshot.virtual_network.as_ref().unwrap().enabled);
        assert_eq!(
            snapshot
                .virtual_network_runtime
                .unwrap()
                .authorization_state,
            VpnAuthorizationState::Revoked
        );
        assert!(snapshot.message.is_empty());
    }

    #[test]
    fn external_vpn_disable_and_missing_status_clear_the_enable_confirmation() {
        let mut snapshot = member(false);
        snapshot.message = "已启用虚拟组网。".into();
        refresh_vpn(&mut snapshot, false, VpnAuthorizationState::NoRevocation);
        assert!(!snapshot.virtual_network.as_ref().unwrap().enabled);
        assert!(snapshot.message.is_empty());

        snapshot = member(false);
        snapshot.message = "已启用虚拟组网。".into();
        apply_virtual_network_read(&mut snapshot, None).unwrap();
        assert!(snapshot.virtual_network.is_none());
        assert!(snapshot.message.is_empty());
    }

    #[test]
    fn vpn_refresh_preserves_unrelated_and_current_confirmations() {
        let mut snapshot = member(false);
        for (message, enabled, authorization) in [
            ("已保存设备名称。", true, VpnAuthorizationState::Revoked),
            (
                "已复制诊断摘要。",
                false,
                VpnAuthorizationState::NoRevocation,
            ),
            (
                "已启用虚拟组网。",
                true,
                VpnAuthorizationState::NoRevocation,
            ),
            (
                "已关闭虚拟组网。",
                false,
                VpnAuthorizationState::NoRevocation,
            ),
        ] {
            snapshot.message = message.into();
            refresh_vpn(&mut snapshot, enabled, authorization);
            assert_eq!(snapshot.message, message);
        }
        refresh_vpn(&mut snapshot, true, VpnAuthorizationState::NoRevocation);
        assert!(
            snapshot.message.is_empty(),
            "external enable supersedes the disable confirmation"
        );
    }

    #[test]
    fn vpn_refresh_removes_the_rendered_enable_confirmation() {
        #[component]
        fn VpnDuringRefresh() -> impl IntoElement {
            let mut snapshot = member(false);
            snapshot.message = "已启用虚拟组网。".into();
            let state = signal(snapshot);
            element::set_interval(Duration::from_secs(1), move || {
                state.update(|snapshot| {
                    refresh_vpn(snapshot, false, VpnAuthorizationState::NoRevocation);
                });
            });
            network_v3::network_view(
                state,
                signal(NetworkTab::VirtualNetwork),
                |_| {},
                QR,
                UiPalette::light(),
            )
        }

        let clock = Clock::manual(SystemTime::UNIX_EPOCH);
        let _clock = clock.enter();
        let mut core = Core::new(ApproxTextEngine, Size::new(Points(800.0), Points(720.0)));
        core.set_content_culling(false);
        core.mount_root(&element::Root::of::<VpnDuringRefresh>());
        let initial = core.commit().expect("virtual network page");
        let banner = initial
            .items
            .iter()
            .find_map(|item| match item {
                MountItem::Text { id, text, .. } if text.text == "已启用虚拟组网。" => {
                    Some(*id)
                }
                _ => None,
            })
            .expect("enable banner before refresh");
        core.run_component_tasks();
        clock.advance_to(clock.now() + Duration::from_secs(1));
        core.run_component_tasks();
        let refreshed = core
            .commit()
            .expect("network page after notification disable");
        assert!(refreshed.items.iter().any(|item| matches!(
            item, MountItem::Delete { id } if *id == banner
        )));
        assert!(refreshed.items.iter().any(|item| matches!(
            item, MountItem::Text { text, .. } if text.text == "未启用"
        )));
        assert!(!refreshed.items.iter().any(|item| matches!(
            item, MountItem::Text { text, .. } if text.text == "已启用虚拟组网。"
        )));
    }

    struct Host(Mutex<HostState>);

    struct HostState {
        status: VirtualNetworkStatusDto,
        rules: Vec<VirtualIpRuleDto>,
        wrong_owner: Option<VerifyingKeyId>,
        reject_peer: Option<VerifyingKeyId>,
        calls: usize,
        next_acl: Option<tokio::sync::oneshot::Receiver<()>>,
    }

    impl Host {
        fn new(snapshot: &Snapshot) -> Self {
            Self(Mutex::new(HostState {
                status: snapshot.virtual_network.clone().unwrap(),
                rules: vec![VirtualIpRuleDto {
                    provider: NAS,
                    peer: LOCAL,
                    selector: tcp(443),
                    effect: VirtualNetworkRuleEffect::Allow,
                }],
                wrong_owner: None,
                reject_peer: None,
                calls: 0,
                next_acl: None,
            }))
        }
    }

    impl HostControl for Host {
        fn call(&self, request: Request) -> HostControlCall<'_> {
            let mut host = self.0.lock().unwrap();
            host.calls += 1;
            let mut gate = None;
            let response = match request {
                Request::VirtualNetworkStatus => Response::VirtualNetworkStatus {
                    status: host.status.clone(),
                },
                Request::VirtualNetworkAcl { provider } => {
                    gate = host.next_acl.take();
                    let provider = host.wrong_owner.or(provider).unwrap_or(LOCAL);
                    Response::VirtualNetworkAcl {
                        snapshot: VirtualNetworkAclSnapshotDto {
                            provider,
                            virtual_ip_rules: host
                                .rules
                                .iter()
                                .filter(|r| r.provider == provider)
                                .cloned()
                                .collect(),
                            subnet_rules: vec![],
                        },
                    }
                }
                Request::SetVirtualIpRule {
                    provider,
                    peer,
                    selector,
                    effect: Some(effect),
                } => {
                    if host.reject_peer == Some(peer) {
                        Response::Error {
                            message: "write rejected".into(),
                        }
                    } else {
                        host.rules.push(VirtualIpRuleDto {
                            provider: provider.unwrap_or(LOCAL),
                            peer,
                            selector,
                            effect,
                        });
                        Response::Ok
                    }
                }
                request => panic!("unexpected ACL request: {request:?}"),
            };
            Box::pin(async move {
                if let Some(gate) = gate {
                    gate.await.unwrap();
                }
                Ok(response)
            })
        }

        fn try_force_release_desktop_input(&self) -> bool {
            false
        }
    }

    struct Harness {
        host: Host,
        state: Mutex<Snapshot>,
    }

    impl Harness {
        fn new(remote_writer: bool) -> Self {
            let state = member(remote_writer);
            Self {
                host: Host::new(&state),
                state: Mutex::new(state),
            }
        }

        fn snapshot(&self) -> Snapshot {
            self.state.lock().unwrap().clone()
        }

        fn host(&self) -> std::sync::MutexGuard<'_, HostState> {
            self.host.0.lock().unwrap()
        }

        async fn run(
            &self,
            action: Action,
        ) -> Result<(), miocube_native::native_client::ClientError> {
            NodeBackend::Service(&self.host)
                .perform_virtual_network(&self.state, action)
                .await
        }
    }

    fn select(provider: VerifyingKeyId) -> Action {
        Action::RefreshVirtualNetworkAcl {
            provider: Some(provider),
        }
    }

    fn save(provider: VerifyingKeyId, peers: Vec<VerifyingKeyId>) -> Action {
        Action::SetVirtualIpRule {
            provider: Some(provider),
            peers,
            selector: tcp(8443),
            effect: Some(VirtualNetworkRuleEffect::Allow),
        }
    }

    #[test]
    fn administrator_without_custody_can_request_and_collect_from_an_ordinary_member() {
        use miocube_types::{DigestId, NodeId};
        use node::DeviceConfirmation;
        const OP: DigestId = DigestId::from_bytes([7; 32]);
        const PEER: NodeId = NodeId::from_bytes([2; 32]);
        static SENT: Mutex<Vec<DeviceConfirmation>> = Mutex::new(Vec::new());
        #[component]
        fn Management() -> impl IntoElement {
            let mut snapshot = member(true);
            snapshot.holds_genesis = false;
            snapshot.device_operations = Some(Arc::new(serde_json::json!({
                "operations": [{
                    "stage": "awaiting_confirmation",
                    "requires_genesis": true,
                    "operation": {"id": OP, "description": {
                        "initiator": LOCAL, "target": LAPTOP, "action": "appoint-administrator"
                    }},
                    "confirmation_routes": {
                        "operation": OP, "confirm_here": false, "request": [PEER], "collect": [PEER]
                    }
                }]
            })));
            network_v3::network_view(
                signal(snapshot),
                signal(NetworkTab::Members),
                |action| {
                    let Action::DeviceConfirmation(action) = action else {
                        panic!("unexpected action")
                    };
                    SENT.lock().unwrap().push(action);
                },
                QR,
                UiPalette::light(),
            )
        }
        let mut core = Core::new(ApproxTextEngine, Size::new(Points(960.), Points(900.)));
        core.set_content_culling(false);
        core.mount_root(&element::Root::of::<Management>());
        let mounted = core.commit().unwrap();
        assert_eq!(
            find_all_press_nodes(&mounted.items, "任命为管理员").len(),
            2
        );
        assert!(find_all_press_nodes(&mounted.items, "用本机凭据确认此项").is_empty());
        for label in ["请求确认", "取回结果"] {
            let button = find_press_node(&mounted.items, label);
            assert!(core.component_event(button, EventKind::Press, &EventPayload::None));
        }
        assert!(matches!(
            SENT.lock().unwrap().as_slice(),
            [
                DeviceConfirmation::Request {
                    operation: OP,
                    peer: PEER
                },
                DeviceConfirmation::Collect {
                    operation: OP,
                    peer: PEER
                },
            ]
        ));
    }

    #[test]
    fn physical_ipv6_conflict_disables_the_mounted_4via6_button() {
        static ACTIONS: Mutex<Vec<Action>> = Mutex::new(Vec::new());
        #[component]
        fn RoutePanel() -> impl IntoElement {
            use miocube_types::virtual_network::{
                SubnetOfferApproval, SubnetOfferDto, SubnetRouteBlockReason,
                SubnetRoutePreflightDto, SubnetRouteViewDto,
            };
            let mut snapshot = member(false);
            let mut bare = SubnetRoutePreflightDto::Available;
            bare.block(
                SubnetRouteBlockReason::PhysicalPrecedenceUnavailable,
                vec![],
            );
            let mut via6 = SubnetRoutePreflightDto::Available;
            via6.block(
                SubnetRouteBlockReason::LocalOverlap,
                vec!["fd12:3456:789a::/48".into()],
            );
            snapshot
                .virtual_network
                .as_mut()
                .unwrap()
                .routes
                .push(SubnetRouteViewDto {
                    route_id: "office".into(),
                    site_id: 7,
                    prefix: "192.168.10.0/24".into(),
                    via6_prefix: "fd12:3456:789a:4601:0:7::/96".into(),
                    label: None,
                    primary_provider: Some(NAS),
                    active_provider: None,
                    preferred_provider: None,
                    offers: vec![SubnetOfferDto {
                        offer_id: miocube_types::DigestId::from_bytes([4; 32]),
                        provider: NAS,
                        prefix: "192.168.10.0/24".into(),
                        route_id: Some("office".into()),
                        backup_for_route_id: None,
                        site_id: Some(7),
                        priority: 1,
                        label: None,
                        approval: SubnetOfferApproval::Approved,
                        has_raw_approval: true,
                        provider_online: true,
                    }],
                    local_accepted: false,
                    accept_mode: None,
                    installed: false,
                    blocked_reason: Some(SubnetRouteBlockReason::Disabled),
                    overlapping_local_subnets: vec![],
                    bare_ipv4_preflight: bare,
                    via6_preflight: via6,
                });
            let status = snapshot.virtual_network.as_mut().unwrap();
            status.can_approve_routes = true;
            status.local_conflict_unresolved = true;
            status.local_conflicts.ipv4 =
                Some(miocube_types::virtual_network::LocalVipConflict::PhysicalOverlap);
            status.local_ipv6 = Some("fd12:3456:789a::1".into());
            let mut conflict = status.routes[0].clone();
            conflict.route_id = "lab".into();
            conflict.primary_provider = None;
            conflict.accept_mode = Some(miocube_types::virtual_network::SubnetAcceptMode::Via6);
            conflict.blocked_reason = Some(SubnetRouteBlockReason::ApprovalConflict);
            conflict.offers[0].route_id = Some("lab".into());
            conflict.offers[0].approval = SubnetOfferApproval::Conflicted;
            conflict.offers[0].offer_id = miocube_types::DigestId::from_bytes([5; 32]);
            conflict.offers.push(SubnetOfferDto {
                offer_id: miocube_types::DigestId::from_bytes([6; 32]),
                provider: LAPTOP,
                ..conflict.offers[0].clone()
            });
            let mut blocked = SubnetRoutePreflightDto::Available;
            blocked.block(SubnetRouteBlockReason::ApprovalConflict, vec![]);
            conflict.bare_ipv4_preflight = blocked.clone();
            conflict.via6_preflight = blocked;
            status.routes.push(conflict);
            network_v3::network_view(
                signal(snapshot),
                signal(NetworkTab::VirtualNetwork),
                |action| ACTIONS.lock().unwrap().push(action),
                QR,
                UiPalette::light(),
            )
        }
        let mut core = Core::new(ApproxTextEngine, Size::new(Points(800.0), Points(720.0)));
        core.set_content_culling(false);
        core.mount_root(&element::Root::of::<RoutePanel>());
        let mounted = core.commit().unwrap();
        assert!(find_all_press_nodes(&mounted.items, "重新申领无冲突地址").is_empty());
        assert!(mounted.items.iter().any(|item| matches!(item,
            MountItem::Text {text, ..} if text.text.contains("物理网络优先")
        )));
        assert!(find_all_press_nodes(&mounted.items, "批准提供者").is_empty());
        let revoke = find_all_press_nodes(&mounted.items, "撤销批准");
        assert_eq!(revoke.len(), 3);
        let cancel = find_press_node(&mounted.items, "取消接受");
        for button in [revoke[2], cancel] {
            assert!(core.component_event(button, EventKind::Press, &EventPayload::None));
        }
        assert!(matches!(ACTIONS.lock().unwrap().as_slice(), [
            Action::RevokeSubnetRoute { offer_id },
            Action::UnacceptSubnetRoute { route_id }
        ] if *offer_id == miocube_types::DigestId::from_bytes([6;32]) && route_id == "lab"));
        let via6 = find_accessible_view(&mounted.items, "以 4via6 接受");
        assert!(mounted.items.iter().any(|item| matches!(item,
            MountItem::ViewProps {id, props, ..} if *id == via6 && props.accessibility.state.disabled
        )));
        assert!(mounted.items.iter().any(|item| matches!(item,
            MountItem::Text {text, ..} if text.text.contains("本机物理 IPv6 网段重叠：fd12:3456:789a::/48")
        )));
        assert!(!mounted.items.iter().any(|item| matches!(item,
            MountItem::Text {text, ..} if text.text.contains("请使用 4via6") || text.text.contains("可使用 4via6")
        )));
    }

    #[test]
    fn operator_refreshes_own_rules_using_the_same_provider_as_the_editor() {
        #[component]
        fn LocalRules() -> impl IntoElement {
            let app = Harness::new(false);
            {
                let mut s = app.state.lock().unwrap();
                s.runtime_mode = RuntimeMode::ServiceAttached {
                    service_name: "miocube (UDS)".into(),
                    pipe_connected: true,
                    agent_active: false,
                    agent_session_id: None,
                };
                s.service_access_tier = Some(miocube_types::host_ipc::LocalApiAccessTier::Operator);
            }
            let state = signal(app.snapshot());
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            network_v3::network_view(
                state,
                signal(NetworkTab::VirtualNetwork),
                move |action| {
                    assert!(matches!(
                        action,
                        Action::RefreshVirtualNetworkAcl {
                            provider: Some(LOCAL)
                        }
                    ));
                    runtime.block_on(app.run(action)).unwrap();
                    assert!(app.snapshot().acl_view().can_save(Some(LOCAL)).is_ok());
                    state.set(app.snapshot());
                },
                QR,
                UiPalette::light(),
            )
        }
        let mut core = Core::new(ApproxTextEngine, Size::new(Points(800.), Points(720.)));
        core.set_content_culling(false);
        core.mount_root(&element::Root::of::<LocalRules>());
        let initial = core.commit().unwrap();
        let rules = press(&mut core, find_press_node(&initial.items, "刷新规则"));
        assert!(!find_all_press_nodes(&rules, "添加规则").is_empty());
    }

    #[test]
    fn member_can_pick_a_remote_provider_and_read_its_rules_without_edit_controls() {
        #[component]
        fn MemberAcl() -> impl IntoElement {
            let app = Harness::new(false);
            let state = signal(app.snapshot());
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            network_v3::network_view(
                state,
                signal(NetworkTab::VirtualNetwork),
                move |action| {
                    runtime.block_on(app.run(action)).unwrap();
                    state.set(app.snapshot());
                },
                QR,
                UiPalette::light(),
            )
        }
        let mut core = Core::new(ApproxTextEngine, Size::new(Points(800.0), Points(720.0)));
        core.set_content_culling(false);
        core.mount_root(&element::Root::of::<MemberAcl>());
        let initial = core.commit().unwrap();
        let picker = find_press_node(&initial.items, "选择提供者");
        assert!(core.component_event(picker, EventKind::Press, &EventPayload::None));
        let menu = core.commit().unwrap();
        let nas = format!("NAS · {}", ui_kit::short_node_id(&NAS.to_string()));
        let select = find_press_node(&menu.items, &nas);
        assert!(core.component_event(select, EventKind::Press, &EventPayload::None));
        let remote = core.commit().unwrap();
        for label in ["tcp · 443", "只读：没有修改其他设备访问规则的权限。"] {
            assert!(
                remote
                    .items
                    .iter()
                    .any(|item| matches!(item, MountItem::Text { text, .. } if text.text == label))
            );
        }
        for label in ["添加规则", "删除规则", "保存规则"] {
            assert!(find_all_press_nodes(&remote.items, label).is_empty());
        }
    }

    #[tokio::test]
    async fn member_can_save_local_rules_but_cannot_write_a_remote_or_stale_snapshot() {
        let app = Harness::new(false);
        app.run(select(LOCAL)).await.unwrap();
        app.run(save(LOCAL, vec![NAS])).await.unwrap();
        let local = app.snapshot().acl_view().rules().unwrap().clone();
        assert_eq!(local.provider, LOCAL);
        assert_eq!(local.virtual_ip_rules[0].selector, tcp(8443));

        app.host().wrong_owner = Some(NAS);
        assert!(app.run(select(LOCAL)).await.is_err());
        assert_eq!(app.snapshot().acl_view().rules(), Some(&local));
        let calls = app.host().calls;
        assert!(app.run(save(LOCAL, vec![NAS])).await.is_err());
        assert_eq!(app.host().calls, calls);

        app.host().wrong_owner = None;
        app.run(select(NAS)).await.unwrap();
        let calls = app.host().calls;
        for action in [
            save(NAS, vec![LOCAL]),
            Action::SetSubnetRule {
                provider: Some(NAS),
                route_id: "office".into(),
                peers: vec![LOCAL],
                sub_prefix: None,
                selector: tcp(443),
                effect: None,
            },
        ] {
            assert!(app.run(action).await.is_err());
        }
        assert_eq!(app.host().calls, calls);
    }

    #[tokio::test]
    async fn permission_loss_preserves_remote_rules_but_stops_writes_before_ipc() {
        let app = Harness::new(true);
        app.run(select(NAS)).await.unwrap();
        app.run(save(NAS, vec![LOCAL])).await.unwrap();
        let before = app.snapshot().acl_view().rules().unwrap().clone();
        assert_eq!(before.virtual_ip_rules.len(), 2);

        app.host().status.can_edit_remote_acl = false;
        app.run(Action::RefreshVirtualNetwork).await.unwrap();
        assert_eq!(app.snapshot().acl_view().rules(), Some(&before));
        assert!(app.snapshot().acl_view().can_save(Some(NAS)).is_err());
        let calls = app.host().calls;
        assert!(app.run(save(NAS, vec![LOCAL])).await.is_err());
        assert_eq!(app.host().calls, calls);
    }

    #[tokio::test]
    async fn a_provider_switch_never_displays_or_submits_the_previous_rules() {
        let app = Harness::new(true);
        app.run(select(NAS)).await.unwrap();
        let (release, gate) = tokio::sync::oneshot::channel();
        {
            let mut host = app.host();
            host.next_acl = Some(gate);
            host.wrong_owner = Some(NAS);
        }
        let mut switch = std::pin::pin!(app.run(select(LAPTOP)));
        tokio::select! {
            biased;
            _ = &mut switch => panic!("read completed before host replied"),
            _ = std::future::ready(()) => {}
        }
        {
            let state = app.snapshot();
            assert_eq!(state.acl_view().selected(), Some(LAPTOP));
            assert!(state.acl_view().rules().is_none());
            assert!(state.acl_view().can_save(Some(LAPTOP)).is_err());
        }
        release.send(()).unwrap();
        assert!(switch.await.is_err());
        {
            let state = app.snapshot();
            assert_eq!(state.acl_view().selected(), Some(LAPTOP));
            assert!(state.acl_view().rules().is_none());
        }
        let calls = app.host().calls;
        for provider in [NAS, LAPTOP] {
            assert!(app.run(save(provider, vec![LOCAL])).await.is_err());
        }
        assert_eq!(app.host().calls, calls);

        app.host().wrong_owner = None;
        app.run(select(LAPTOP)).await.unwrap();
        assert!(
            app.snapshot()
                .acl_view()
                .rules()
                .unwrap()
                .virtual_ip_rules
                .is_empty()
        );
        let calls = app.host().calls;
        assert!(app.run(save(NAS, vec![LOCAL])).await.is_err());
        assert_eq!(app.host().calls, calls);
    }

    #[tokio::test]
    async fn partial_write_refreshes_the_selected_provider_from_the_host() {
        let app = Harness::new(true);
        app.run(select(NAS)).await.unwrap();
        app.host().reject_peer = Some(LAPTOP);
        let error = app.run(save(NAS, vec![LOCAL, LAPTOP])).await.unwrap_err();
        assert!(error.to_string().contains("已更新 1 条规则"));
        let state = app.snapshot();
        let result = state.acl_view().rules().unwrap();
        assert_eq!(result.provider, NAS);
        assert_eq!(result.virtual_ip_rules.len(), 2);
        assert_eq!(result.virtual_ip_rules[1].peer, LOCAL);
        assert_eq!(result.virtual_ip_rules[1].selector, tcp(8443));
    }

    #[tokio::test]
    async fn guest_offline_and_removed_members_cannot_reuse_a_loaded_acl() {
        let app = Harness::new(true);
        app.run(select(NAS)).await.unwrap();
        let loaded = app.snapshot();
        let calls = app.host().calls;
        for snapshot in [
            Snapshot {
                guest_mode: true,
                ..loaded.clone()
            },
            Snapshot {
                stage: Stage::Down,
                ..loaded.clone()
            },
            Snapshot {
                devices: loaded.devices.iter().filter(|d| !d.own).cloned().collect(),
                ..loaded.clone()
            },
        ] {
            assert!(snapshot.acl_view().providers().next().is_none());
            assert!(snapshot.acl_view().rules().is_none());
            *app.state.lock().unwrap() = snapshot;
            assert!(app.run(select(NAS)).await.is_err());
            assert!(app.run(save(NAS, vec![LOCAL])).await.is_err());
        }
        assert_eq!(app.host().calls, calls);
    }
}

#[test]
fn offline_recovery_verification_masks_the_pasted_card_and_dispatches_it_as_text() {
    static WORKER: OnceLock<Worker> = OnceLock::new();
    static ACTIONS: Mutex<Option<UnboundedReceiver<crate::node::Submission>>> = Mutex::new(None);

    #[component]
    fn OfflineRecovery() -> impl IntoElement {
        let worker = WORKER.get_or_init(|| {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            *ACTIONS.lock().unwrap() = Some(receiver);
            Worker {
                sender,
                state: Arc::new(Mutex::new(Snapshot::default())),
                #[cfg(all(windows, feature = "host-runtime"))]
                active_client: Default::default(),
            }
        });
        Ui::new(
            worker,
            Snapshot {
                stage: Stage::New,
                ..Default::default()
            },
        )
        .screen_region()
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(720.0)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<OfflineRecovery>());
    let welcome = core.commit().expect("welcome gallery");
    let settings = press(&mut core, find_accessible_view(&welcome.items, "设置"));
    let backup = press(
        &mut core,
        find_accessible_view(&settings, "安全、备份与退出网络"),
    );
    let open = find_press_node(&backup, "开始校验");
    let form = press(&mut core, open);
    let (card, config) = find_input_config(&form, "恢复卡文本内容");
    assert!(
        config.secure,
        "pasted cards must not be readable via UI Automation"
    );
    let paper = find_press_node(&form, "纸质恢复卡");
    press(&mut core, paper);
    // Path-like pasted text is still a payload, never a request to read a file.
    let payload = "C:\\fixture\\not-a-file.txt";
    assert!(core.component_event(
        card,
        EventKind::ChangeText,
        &EventPayload::Text {
            text: payload.into(),
            count: 1,
        }
    ));
    let filled = core.commit().expect("recovery verification enabled");
    let verify = find_press_node(&filled.items, "开始校验");
    assert!(core.component_event(verify, EventKind::Press, &EventPayload::None));
    assert!(matches!(
        ACTIONS.lock().unwrap().as_mut().unwrap().try_recv().unwrap().action,
        Action::VerifyRecoveryCard {
            source: node::RecoveryCardSource::Pasted(card),
            passphrase: None,
        } if card.as_str() == payload
    ));
}

#[test]
fn recovery_export_requires_a_masked_passphrase() {
    static WORKER: OnceLock<Worker> = OnceLock::new();
    static ACTIONS: Mutex<Option<UnboundedReceiver<crate::node::Submission>>> = Mutex::new(None);

    #[component]
    fn RecoveryScreen() -> impl IntoElement {
        let worker = WORKER.get_or_init(|| {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            *ACTIONS.lock().unwrap() = Some(receiver);
            Worker {
                sender,
                state: Arc::new(Mutex::new(Snapshot::default())),
                #[cfg(all(windows, feature = "host-runtime"))]
                active_client: Default::default(),
            }
        });
        Ui::new(
            worker,
            Snapshot {
                stage: Stage::Recovery,
                ..Default::default()
            },
        )
        .screen_region()
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(480.0)));
    core.set_environment(Environment {
        file_requests: true,
        ..Default::default()
    });
    core.mount_root(&element::Root::of::<RecoveryScreen>());
    let mounted = core.commit().expect("recovery panel mounted");
    assert_eq!(
        mounted
            .items
            .iter()
            .filter(|item| matches!(
                item, MountItem::Input { config, .. } if config.secure
            ))
            .count(),
        2
    );
    assert!(mounted.items.iter().any(|item| matches!(
        item, MountItem::Text { text, .. } if text.text == "保存加密恢复卡"
    )));
    assert!(find_all_press_nodes(&mounted.items, "保存加密恢复卡").is_empty());
    core.run_component_tasks();
    assert!(
        !core
            .commit()
            .is_some_and(|batch| batch.items.iter().any(|item| {
                matches!(
                    item,
                    MountItem::Command {
                        command: nsh_core::Command::FileRequest { .. },
                        ..
                    }
                )
            })),
        "empty passphrases must not open a save dialog"
    );
    assert!(matches!(
        ACTIONS.lock().unwrap().as_mut().unwrap().try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}

fn assert_primary_navigation(items: &[MountItem]) {
    assert!(
        items.iter().any(|item| matches!(
            item,
            MountItem::Text { text, .. }
                if matches!(text.text.as_str(), "我的设备" | "远程开发" | "虚拟私网")
        )),
        "Continuity titlebar must render the active lens title"
    );
    for label in ["状态与快捷控制", "添加设备", "设置"] {
        find_accessible_view(items, label);
    }
    for old in ["桌面串流", "链路信息", "文件", "链路", "网络"] {
        assert!(find_all_press_nodes(items, old).is_empty(), "{old}");
    }
}

fn assert_no_developer_ui(items: &[MountItem]) {
    for item in items {
        if let MountItem::Text { text, .. } = item {
            assert_ne!(text.text, "实时诊断");
            for marker in [
                "复制诊断摘要",
                "链路：会话",
                "服务：文件",
                "条数据路径",
                "文件传输诊断",
                "传输路径：",
                "(活动 ",
                "/收",
                "供数 ",
                "当前格式：",
                "粘贴速率：",
                "布局 v",
                "最近中断原因：无",
                "拖放：无",
                "解码及绘制",
                "解码帧 ",
            ] {
                assert!(!text.text.contains(marker), "unexpected {}", text.text);
            }
        }
    }
}

pub(crate) fn press(core: &mut Core<ApproxTextEngine>, node: u32) -> Vec<MountItem> {
    assert!(core.component_event(node, EventKind::Press, &EventPayload::None));
    core.commit().expect("interaction changed the UI").items
}

pub(crate) fn product_ui() -> Ui {
    use miocube_types::desktop_stream::{ViewerPhase, ViewerStatus};
    use node::AclService::{Clipboard, DesktopInput, DesktopStream, Files};

    static WORKER: OnceLock<Worker> = OnceLock::new();
    let worker = WORKER.get_or_init(|| Worker {
        sender: tokio::sync::mpsc::unbounded_channel().0,
        state: Arc::new(Mutex::new(Snapshot::default())),
        #[cfg(all(windows, feature = "host-runtime"))]
        active_client: Default::default(),
    });
    let local = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
    let peer = "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c";
    let mut snapshot = Snapshot {
        stage: Stage::Ready,
        devices: vec![
            node::Device {
                id: local.into(),
                display_name: Some("Local".into()),
                own: true,
                administrator: true,
            },
            node::Device {
                id: peer.into(),
                display_name: Some("Remote".into()),
                own: false,
                administrator: false,
            },
        ],
        administrator: true,
        host_features: Some(node::HostFeaturesSnapshot {
            local_acl: Some(node::LocalAclSnapshot {
                provider: local.parse().unwrap(),
                services: [Files, DesktopStream, DesktopInput, Clipboard]
                    .map(|service| node::AclServiceSummary {
                        service,
                        enabled: false,
                        supported: true,
                        active: None,
                        members_default_allow: false,
                        peer_rules: BTreeMap::new(),
                    })
                    .into(),
            }),
            remote_acl: Some(node::RemoteAclSnapshot {
                subject: local.parse().unwrap(),
                services: [Files, DesktopStream]
                    .map(|service| node::RemoteAclServiceSummary {
                        provider: peer.parse().unwrap(),
                        service,
                        enabled: Some(true),
                        supported: Some(true),
                        allowed: true,
                        members_default_allow: false,
                        peer_rules: Default::default(),
                        saved_revision: None,
                    })
                    .into(),
            }),
            ..Default::default()
        }),
        clipboard: Some(clipboard::Panel::from_test_status(ClipboardStatus {
            capability: clipboard_capability(),
            enabled: true,
            announced: 1,
            received: 0,
            installed: 0,
            served: 0,
            body_bytes: 0,
            rendered: 0,
            failed: 0,
            paste_rate_bytes_per_sec: 0,
            paste_active: false,
            current_formats: vec![Format::PlainUtf8],
            last_error: None,
        })),
        ..Default::default()
    };
    #[cfg(feature = "host-runtime")]
    {
        snapshot.links = links::Snapshot::from_test_parts(
            Some(MemberLinks {
                network: links::tests::test_network(0),
                peers: vec![MemberLink {
                    peer: links::tests::test_peer(1),
                    display_name: Some("Remote".into()),
                    session: None,
                }],
                member_data_relay_enabled: true,
                member_data_relay_available: true,
            }),
            None,
        );
    }
    snapshot.desktop_input =
        desktop_input::ViewState::with_status(input_values::DesktopInputStatus {
            capable: true,
            enabled: true,
            available: true,
            layout_version: Some((7, local.parse().unwrap())),
            layout_pending_peers: Some(0),
            ..Default::default()
        });
    snapshot.desktop_stream.set_test_playback(ViewerStatus {
        phase: ViewerPhase::Live,
        fps: 57,
        kbps: 1200,
        decode_present_ms: Some(16),
        ..Default::default()
    });
    Ui::new(worker, snapshot)
}

#[derive(Clone, PartialEq, Props)]
struct ServeInventoryFixture {
    has_rule: Option<bool>,
}

#[component]
fn ServeInventory(props: ServeInventoryFixture) -> impl IntoElement {
    let ui = product_ui();
    ui.state.update(|snapshot| {
        // Other sections can be present without having read provider rules.
        let features = snapshot.host_features.as_mut().unwrap();
        features.forward_rules = Some(Vec::new());
        features.serve_rules = props.has_rule.map(|has_rule| {
            if has_rule {
                vec![node::ServeRuleSummary {
                    id: "local-http".into(),
                    name: "独立读回的规则".into(),
                    protocol: node::ServeRuleProtocol::Tcp,
                    target: "127.0.0.1:8080".parse().unwrap(),
                    enabled: true,
                    master_enabled: true,
                    allowed_peers: vec![],
                }]
            } else {
                Vec::new()
            }
        });
    });
    device_services_v3::local_services_view(ui.state, std::rc::Rc::new(|_| {}), UiPalette::light())
}

#[test]
fn provider_inventory_distinguishes_unread_empty_and_reported_rules() {
    for (has_rule, expected) in [
        (None, "对外服务白名单不可用"),
        (Some(false), "暂无对外服务"),
        (Some(true), "独立读回的规则"),
    ] {
        let mut core = Core::new(ApproxTextEngine, Size::new(Points(1080.), Points(920.)));
        core.set_content_culling(false);
        core.mount_root(&element::Root::new::<ServeInventory>(move || {
            ServeInventoryFixture { has_rule }
        }));
        let mounted = core.commit().unwrap();
        for label in ["对外服务白名单不可用", "暂无对外服务", "独立读回的规则"]
        {
            assert_eq!(
                mounted.items.iter().any(|item| matches!(
                    item, MountItem::Text { text, .. } if text.text == label
                )),
                label == expected,
                "{expected}: {label}"
            );
        }
    }
}

#[cfg(all(target_os = "linux", feature = "host-runtime"))]
#[test]
fn x11_master_and_peer_switches_dispatch_from_the_same_off_row() {
    use miocube_native::linux_desktop_session::SessionKind;
    use node::AclService::DesktopStream;

    static ACTIONS: Mutex<Vec<Action>> = Mutex::new(Vec::new());
    #[component]
    fn StreamAccess() -> impl IntoElement {
        let ui = product_ui();
        ui.state.update(|snapshot| {
            let acl = snapshot
                .host_features
                .as_mut()
                .unwrap()
                .local_acl
                .as_mut()
                .unwrap();
            acl.services.retain(|row| row.service == DesktopStream);
            acl.services[0].supported = SessionKind::X11.can_host_desktop_stream();
            acl.services[0].active = Some(false);
        });
        device_services_v3::local_services_view(
            ui.state,
            Rc::new(|action| ACTIONS.lock().unwrap().push(action)),
            UiPalette::light(),
        )
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(960.), Points(900.)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<StreamAccess>());
    let home = core.commit().unwrap().items;
    let master = find_accessible_view(&home, "被看桌面（桌面串流）开关");
    let list = press(&mut core, find_press_node(&home, "授权设备"));
    let peer = find_accessible_view(
        &list,
        "允许 Remote 使用被看桌面（桌面串流） · 3d4017…f4660c",
    );
    for id in [peer, master] {
        assert!(core.component_event(id, EventKind::Press, &EventPayload::None));
    }
    assert!(matches!(ACTIONS.lock().unwrap().as_slice(), [
        Action::SetLocalServicePeerRule { service: DesktopStream, peer, allowed: true },
        Action::SetLocalServiceEnabled { service: DesktopStream, enabled: true }
    ] if peer.to_string() == "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c"));
}

#[component]
fn ProductWorkbench() -> impl IntoElement {
    product_ui().screen_region()
}

#[test]
fn product_navigation_reaches_service_and_peer_tools_without_debug() {
    let mut core = Core::new(ApproxTextEngine, Size::new(Points(1080.), Points(920.)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<ProductWorkbench>());
    let home = core.commit().unwrap().items;
    assert_primary_navigation(&home);
    assert_no_developer_ui(&home);

    for switch_label in [
        "开关共享键鼠",
        "开关远程桌面",
        "开关通用剪贴板",
        "开关跨设备通知",
    ] {
        find_accessible_view(&home, switch_label);
    }

    let desk = press(&mut core, find_press_node(&home, "编排 ›"));
    assert_no_developer_ui(&desk);
    assert!(desk.iter().any(|item| matches!(
        item, MountItem::Text { text, .. } if text.text == "布局已同步"
    )));
    press(&mut core, find_accessible_view(&desk, "关闭"));

    let clip = press(&mut core, find_press_node(&home, "通用剪贴板"));
    assert_no_developer_ui(&clip);
    find_accessible_view(&clip, "启用通用剪贴板");
    press(&mut core, find_accessible_view(&clip, "关闭"));

    let files_opts = press(&mut core, find_press_node(&home, "接收文件"));
    assert_no_developer_ui(&files_opts);
    find_accessible_view(&files_opts, "允许接收文件");
    press(&mut core, find_accessible_view(&files_opts, "关闭"));

    let settings = press(&mut core, find_accessible_view(&home, "设置"));
    assert_no_developer_ui(&settings);
    assert!(!settings.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text == "本机共享与权限" || text.text == "文件保存位置"
    )));
    let advanced = press(&mut core, find_accessible_view(&settings, "进阶能力与调试"));
    let relay = press(&mut core, find_accessible_view(&advanced, "网络中继"));
    assert_no_developer_ui(&relay);
    find_accessible_view(&relay, "允许本机临时协助转发");
    press(&mut core, find_accessible_view(&relay, "关闭"));

    let expanded = press(&mut core, find_press_node(&home, "当前离线 (1 台) · Remote"));
    let peer = press(&mut core, find_accessible_view(&expanded, "单机选项"));
    assert_no_developer_ui(&peer);
    assert!(peer.iter().any(|item| matches!(
        item, MountItem::Text { text, .. } if text.text == "Remote · 单机选项"
    )));
    find_press_node(&peer, "看桌面");
    find_press_node(&peer, "↑ 发文件");
    find_press_node(&peer, "高级权限与成员治理");
}

#[test]
fn settings_switch_mounts_and_removes_debug_and_survives_reload() {
    static STORE: OnceLock<ui_preferences::UiPreferencesStore> = OnceLock::new();

    #[component]
    fn ProfileWorkbench() -> impl IntoElement {
        let ui = product_ui();
        ui.load_preferences(STORE.get().cloned(), false);
        ui.screen_region()
    }

    let profile = ui_preferences::tests::TestProfile::new();
    STORE.set(profile.store()).unwrap();
    let mount = || {
        let mut core = Core::new(ApproxTextEngine, Size::new(Points(960.), Points(900.)));
        core.set_content_culling(false);
        core.mount_root(&element::Root::of::<ProfileWorkbench>());
        let home = core.commit().unwrap().items;
        assert_primary_navigation(&home);
        (core, home)
    };
    let (mut core, home) = mount();
    assert_no_developer_ui(&home);
    let settings = press(&mut core, find_accessible_view(&home, "设置"));
    let advanced = press(&mut core, find_accessible_view(&settings, "进阶能力与调试"));
    let toggle = find_accessible_view(&advanced, "开发者实时诊断条");
    let enabled = press(&mut core, toggle);
    find_press_node(&enabled, "打开自诊断");
    assert!(enabled.iter().any(|item| matches!(
        item, MountItem::Text { text, .. } if text.text.contains("SVC:UP") && text.text.contains("链路：会话")
    )));
    assert!(profile.store().load().developer_debug);
    drop(core);

    let (mut core, home) = mount();
    let diag = find_press_node(&home, "打开自诊断");
    assert!(home.iter().any(|item| matches!(
        item, MountItem::Text { text, .. } if text.text.contains("SVC:UP") && text.text.contains("链路：会话")
    )));
    let settings = press(&mut core, find_accessible_view(&home, "设置"));
    let advanced = press(&mut core, find_accessible_view(&settings, "进阶能力与调试"));
    let toggle = find_accessible_view(&advanced, "开发者实时诊断条");
    let disabled = press(&mut core, toggle);
    assert!(disabled.iter().any(|item| matches!(
        item, MountItem::Delete { id } | MountItem::Remove { id } if *id == diag
    )));
    assert!(!profile.store().load().developer_debug);
}

#[test]
fn temporary_debug_does_not_leak_into_saved_preferences() {
    #[component]
    fn TemporaryDebug() -> impl IntoElement {
        let profile = ui_preferences::tests::TestProfile::new();
        let ui = product_ui();
        ui.load_preferences(Some(profile.store()), true);
        assert!(ui.save_preference(|prefs| prefs.close_to_tray = false));
        let saved = profile.store().load();
        assert!(!saved.close_to_tray);
        assert!(!saved.developer_debug);
        ui.screen_region()
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(960.), Points(900.)));
    core.mount_root(&element::Root::of::<TemporaryDebug>());
    let home = core.commit().unwrap().items;
    assert_primary_navigation(&home);
    find_press_node(&home, "打开自诊断");
    assert!(home.iter().any(|item| matches!(
        item, MountItem::Text { text, .. } if text.text.contains("SVC:UP") && text.text.contains("链路：会话")
    )));
}

#[test]
fn compact_navigation_keeps_four_tabs_with_or_without_debug() {
    #[derive(Clone, PartialEq, Props)]
    struct CompactFixture {
        debug: bool,
        lenses: bool,
    }

    #[component]
    fn CompactBar(props: CompactFixture) -> impl IntoElement {
        let ui = product_ui();
        ui.load_preferences(None, props.debug);
        if props.lenses {
            ui.dev_lens_enabled.set(true);
            ui.mesh_lens_enabled.set(true);
        }
        ui.compact_navigation(UiPalette::light())
    }

    for debug in [false, true] {
        let mut core = Core::new(ApproxTextEngine, Size::new(Points(390.), Points(844.)));
        core.set_content_culling(false);
        core.mount_root(&element::Root::new::<CompactBar>(move || CompactFixture {
            debug,
            lenses: false,
        }));
        let hidden = core.commit().unwrap().items;
        assert!(find_all_press_nodes(&hidden, "日常").is_empty());

        let mut core = Core::new(ApproxTextEngine, Size::new(Points(390.), Points(844.)));
        core.set_content_culling(false);
        core.mount_root(&element::Root::new::<CompactBar>(move || CompactFixture {
            debug,
            lenses: true,
        }));
        let shown = core.commit().unwrap().items;
        for label in ["日常", "开发", "私网"] {
            assert_eq!(find_all_press_nodes(&shown, label).len(), 1, "{label}");
        }
    }
}

#[test]
fn ready_screen_keeps_unchanged_controls_during_refresh() {
    let clock = Clock::manual(SystemTime::UNIX_EPOCH);
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(480.0)));
    // Include the offline rows below the fold when checking keyed updates.
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<ReadyDuringRefresh>());
    let initial = core.commit().expect("ready screen mounted");
    assert_primary_navigation(&initial.items);
    let settings_btn = find_accessible_view(&initial.items, "设置");
    let [desk_btn, approve_btn, diag_btn] = ["编排 ›", "批准加入", "打开自诊断"]
        .map(|label| find_press_node(&initial.items, label));
    let controls = [desk_btn, approve_btn, diag_btn, settings_btn];
    let expanded_offline = press(
        &mut core,
        find_press_node(&initial.items, "当前离线 (1 台) · Original peer"),
    );
    let detail_control = find_accessible_view(&expanded_offline, "单机选项");
    let peer_name = expanded_offline
        .iter()
        .find_map(|item| match item {
            MountItem::Text { id, text, .. } if text.text == "Original peer" => Some(*id),
            _ => None,
        })
        .expect("original offline peer name");

    core.run_component_tasks();
    clock.advance_to(clock.now() + Duration::from_secs(2));
    core.run_component_tasks();
    let refreshed = core.commit().expect("status refresh applied");
    assert!(refreshed.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "Updated status")
    }));
    assert!(
        !refreshed.items.iter().any(|item| matches!(
            item, MountItem::Delete { id } if controls.contains(id) || *id == detail_control
        )),
        "status refresh deleted unchanged controls"
    );

    clock.advance_to(clock.now() + Duration::from_secs(2));
    core.run_component_tasks();
    let refreshed = core.commit().expect("device refresh applied");
    assert!(
        refreshed.items.iter().any(|item| matches!(
            item, MountItem::Text { id, text, .. }
                if *id == peer_name && text.text == "Renamed peer"
        )),
        "peer name must update on the existing row"
    );
    assert!(
        refreshed.items.iter().any(|item| {
            matches!(item, MountItem::Text { text, .. } if text.text == "New peer")
        }),
        "a new offline peer must appear on the same refresh"
    );
    assert!(
        !refreshed.items.iter().any(|item| matches!(
            item, MountItem::Delete { id } if controls.contains(id) || *id == detail_control
        )),
        "device refresh deleted unchanged controls"
    );
    let settings = press(&mut core, settings_btn);
    assert!(settings.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "安全、备份与退出网络")
    }));
    press(&mut core, find_accessible_view(&settings, "关闭"));
    let desk = press(&mut core, desk_btn);
    assert!(desk.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "共享键鼠 · 多屏刚体桌垫")
    }));
    assert!(!desk.iter().any(|item| {
        matches!(item, MountItem::Delete { id } | MountItem::Remove { id } if *id == diag_btn)
    }));
}

#[test]
fn devices_detail_round_trip_restores_search_and_scroll() {
    let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(480.0)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<ReadyDuringRefresh>());
    let home = core.commit().expect("Devices home");
    let devices_scroll = home
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Events { id, events } if events.contains(EventKind::Scroll) => Some(*id),
            _ => None,
        })
        .expect("Devices home scroll");
    let settings_btn = find_accessible_view(&home.items, "设置");
    let diag_btn = find_press_node(&home.items, "打开自诊断");

    assert!(core.component_event(
        devices_scroll,
        EventKind::Scroll,
        &EventPayload::Scroll(point(px(0.0), px(82.0)))
    ));
    core.commit();
    let settings = press(&mut core, settings_btn);
    let advanced = press(&mut core, find_accessible_view(&settings, "进阶能力与调试"));
    let close_btn = find_accessible_view(&advanced, "关闭");
    let with_dev = press(&mut core, find_accessible_view(&advanced, "远程开发"));
    press(&mut core, close_btn);
    let dev_page = press(&mut core, find_press_node(&with_dev, "开发"));
    assert!(dev_page.iter().any(|item| matches!(
        item, MountItem::Text { text, .. } if text.text == "远程开发"
    )));
    let returned = press(&mut core, find_press_node(&with_dev, "日常"));
    assert!(returned.iter().any(|item| matches!(
        item, MountItem::Command {
            command: nsh_core::Command::ScrollTo { x, y, animated: false }, ..
        } if *x == Points(0.0) && *y == Points(82.0)
    )));
    assert!(core.component_event(diag_btn, EventKind::Press, &EventPayload::None));
}

#[test]
fn launch_deep_link_prefills_join_and_ready_waits_for_explicit_entry() {
    static WORKER: OnceLock<Worker> = OnceLock::new();
    static ACTIONS: Mutex<Option<UnboundedReceiver<crate::node::Submission>>> = Mutex::new(None);

    #[component]
    fn JoiningGallery() -> impl IntoElement {
        let worker = WORKER.get_or_init(|| {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            *ACTIONS.lock().unwrap() = Some(receiver);
            Worker {
                sender,
                state: Arc::new(Mutex::new(Snapshot::default())),
                #[cfg(all(windows, feature = "host-runtime"))]
                active_client: Default::default(),
            }
        });
        let ui = Ui::new(worker, Snapshot::default());
        ui.load_link("miocube-onboarding://invite/example-join");
        element::set_interval(Duration::from_secs(1), move || {
            let stage = ui.state.with_untracked(|state| match state.stage {
                Stage::Starting => Stage::New,
                Stage::New => Stage::Contacting,
                _ => Stage::Ready,
            });
            ui.apply_snapshot(with_local_member(Snapshot {
                stage,
                ..Default::default()
            }));
        });
        ui.screen_region()
    }

    let clock = Clock::manual(SystemTime::UNIX_EPOCH);
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, Size::new(Points(960.0), Points(700.0)));
    core.mount_root(&element::Root::of::<JoiningGallery>());
    let starting = core.commit().expect("startup gallery");
    assert!(find_all_press_nodes(&starting.items, "跨屏").is_empty());
    core.run_component_tasks();
    clock.advance_to(clock.now() + Duration::from_secs(1));
    core.run_component_tasks();
    let welcome = core.commit().expect("join form after startup");
    let join = find_press_node(&welcome.items, "加入");
    assert!(core.component_event(join, EventKind::Press, &EventPayload::None));
    assert!(
        matches!(ACTIONS.lock().unwrap().as_mut().unwrap().try_recv().unwrap().action,
        Action::Join { invitation, alias, precode: false }
            if invitation.as_str() == "miocube://invite/example-join" && alias.is_empty())
    );
    core.commit();
    for _ in 0..2 {
        clock.advance_to(clock.now() + Duration::from_secs(1));
        core.run_component_tasks();
    }
    let ready = core.commit().expect("join completion");
    assert!(find_all_press_nodes(&ready.items, "跨屏").is_empty());
    let enter = find_press_node(&ready.items, "开始使用");
    assert!(core.component_event(enter, EventKind::Press, &EventPayload::None));
    let workbench = core.commit().expect("explicitly entered workbench");
    // The unified topbar already mounted the title before pressing "开始使用";
    // verify the newly mounted workbench controls and topbar add-device action.
    find_accessible_view(&workbench.items, "添加设备");
    for switch_label in [
        "开关共享键鼠",
        "开关远程桌面",
        "开关通用剪贴板",
        "开关跨设备通知",
    ] {
        find_accessible_view(&workbench.items, switch_label);
    }
    assert_no_developer_ui(&workbench.items);
}

#[cfg(feature = "host-runtime")]
#[test]
fn pasting_an_invitation_link_preserves_precode_mode_and_requires_a_token() {
    use miocube_native::native_client::{ClientInvitation, EndpointId};

    static WORKER: OnceLock<Worker> = OnceLock::new();
    static ACTIONS: Mutex<Option<UnboundedReceiver<crate::node::Submission>>> = Mutex::new(None);
    let mut key = [0x66; 32];
    key[0] = 0x58;
    let endpoint = EndpointId::from_bytes(&key).unwrap();
    let mut material = [42; 96];
    material[..32].copy_from_slice(&key);
    material[64..].copy_from_slice(&key);
    let mut token = [7; 128];
    token[..96].copy_from_slice(&material);
    let make_link = |precode| {
        ClientInvitation::new(material, endpoint.into(), precode, Default::default())
            .unwrap()
            .text()
            .unwrap()
    };

    #[component]
    fn PrecodeGallery() -> impl IntoElement {
        let worker = WORKER.get_or_init(|| {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            *ACTIONS.lock().unwrap() = Some(receiver);
            Worker {
                sender,
                state: Arc::new(Mutex::new(Snapshot::default())),
                #[cfg(all(windows, feature = "host-runtime"))]
                active_client: Default::default(),
            }
        });
        Ui::new(
            worker,
            Snapshot {
                stage: Stage::New,
                ..Default::default()
            },
        )
        .screen_region()
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(720.0)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<PrecodeGallery>());
    let welcome = core.commit().expect("welcome gallery");
    let join = find_press_node(&welcome.items, "加入已有网络");
    assert!(core.component_event(join, EventKind::Press, &EventPayload::None));
    assert!(matches!(
        ACTIONS
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .try_recv()
            .unwrap()
            .action,
        Action::Pair(alias) if alias.is_empty()
    ));
    let form = core.commit().expect("join form");
    let input = find_accessible_view(&form.items, "邀请链接或入网码");
    assert!(form.items.iter().any(|item| matches!(
        item, MountItem::Input { id, .. } if *id == input
    )));

    let plain_link = make_link(None);
    let precode_link = make_link(Some(token));
    for (count, link, expected_precode) in [
        (1, plain_link, false),
        (2, precode_link, true),
    ] {
        assert!(core.component_event(
            input,
            EventKind::ChangeText,
            &EventPayload::Text {
                text: link.clone(),
                count,
            }
        ));
        let ready = core.commit().expect("join submit enabled");
        assert!(!ready.items.iter().any(|item| matches!(
            item, MountItem::Delete { id } if *id == input
        )));
        let submit = find_press_node(&ready.items, "加入");
        assert!(core.component_event(submit, EventKind::Press, &EventPayload::None));
        assert!(matches!(
            ACTIONS
                .lock()
                .unwrap()
                .as_mut()
                .unwrap()
                .try_recv()
                .unwrap()
                .action,
            Action::Join { invitation, alias, precode }
                if invitation.as_str() == link.as_str()
                    && alias.is_empty()
                    && precode == expected_precode
        ));
        let _ = core.commit();
    }
}

#[test]
fn pairing_reattach_displays_only_the_current_admin_projection() {
    use miocube_types::host_ipc::LocalApiAccessTier;

    #[component]
    fn PairingReattach() -> impl IntoElement {
        let ui = product_ui();
        ui.state.update(|state| {
            state.stage = Stage::Pairing;
            state.service_access_tier = Some(LocalApiAccessTier::Admin);
            state.code = "current pairing information".into();
        });
        view()
            .child(control("降为只读", move || {
                ui.state
                    .update(|state| state.service_access_tier = Some(LocalApiAccessTier::ReadOnly));
            }))
            .child(ui.screen_region())
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(1080.), Points(920.)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<PairingReattach>());
    let ready = core.commit().unwrap().items;
    let copy = find_press_node(&ready, "复制配对链接");
    let restricted = press(&mut core, find_press_node(&ready, "降为只读"));
    assert!(restricted.iter().any(|item| matches!(
        item, MountItem::Delete { id } if *id == copy
    )));
    assert!(restricted.iter().any(|item| matches!(
        item, MountItem::Text { text, .. } if text.text == "配对二维码仅本机管理员可查看。"
    )));
}

#[test]
fn paused_gallery_runs_netcheck_and_displays_the_result_without_resuming() {
    use miocube_types::host_ipc::{
        LocalApiNetcheckSummary, LocalApiRelayLatencyDto, RelayProbeOutcome::*,
    };

    static WORKER: OnceLock<Worker> = OnceLock::new();
    static ACTIONS: Mutex<Option<UnboundedReceiver<crate::node::Submission>>> = Mutex::new(None);

    #[component]
    fn PausedGallery() -> impl IntoElement {
        let worker = WORKER.get_or_init(|| {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            *ACTIONS.lock().unwrap() = Some(receiver);
            Worker {
                sender,
                state: Arc::new(Mutex::new(Snapshot::default())),
                #[cfg(all(windows, feature = "host-runtime"))]
                active_client: Default::default(),
            }
        });
        let ui = Ui::new(
            worker,
            Snapshot {
                stage: Stage::Down,
                network_paused: true,
                ..Default::default()
            },
        );
        let delivered = std::cell::Cell::new(false);
        element::set_interval(Duration::from_secs(1), move || {
            if delivered.replace(true) {
                return;
            }
            ui.state.update(|state| {
                state.netcheck = node::NetcheckState::Ready(node::NetcheckReport {
                    captured_at_unix_ms: 1000,
                    udp_available: false,
                    local_ipv4: Some(true),
                    local_ipv6: None,
                    ipv4: None,
                    ipv6: None,
                    mapping_varies_by_dest_ip: None,
                    hairpinning: None,
                    upnp: None,
                    nat_pmp: None,
                    pcp: None,
                    preferred_relay: None,
                    relays: [
                        TimedOut,
                        TimedOut,
                        Unreachable,
                        Reachable { rtt_ms: 0 },
                        NotProbed,
                    ]
                    .into_iter()
                    .enumerate()
                    .map(|(i, probe)| LocalApiRelayLatencyDto {
                        name: format!("relay{i}"),
                        url: format!("https://relay{i}.example"),
                        probe,
                        preferred: i == 3,
                        session_active: false,
                        cold_handshake_rtt_ms: None,
                    })
                    .collect(),
                    https_observations: Vec::new(),
                    captive_portal_suspected: None,
                    summary_zh: "未观测到外网连接".into(),
                    summary_code: LocalApiNetcheckSummary::Offline,
                    diagnostics_redacted: true,
                });
            });
        });
        ui.screen_region()
    }

    let clock = Clock::manual(SystemTime::UNIX_EPOCH);
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(720.0)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<PausedGallery>());
    let paused = core.commit().expect("paused gallery");
    let resume = find_press_node(&paused.items, "恢复同步");
    let popover = press(
        &mut core,
        find_accessible_view(&paused.items, "状态与快捷控制"),
    );
    let diag = press(&mut core, find_accessible_view(&popover, "连接体检"));
    assert!(matches!(
        ACTIONS
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .try_recv()
            .unwrap()
            .action,
        Action::RunNetcheck
    ));
    let details = press(&mut core, find_press_node(&diag, "技术参数"));
    assert!(details.iter().any(|item| matches!(
        item, MountItem::Text { text, .. } if text.text.contains("不进行出站探测")
    )));
    let run = find_press_node(&details, "运行网络体检");
    assert!(core.component_event(run, EventKind::Press, &EventPayload::None));
    assert!(matches!(
        ACTIONS
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .try_recv()
            .unwrap()
            .action,
        Action::RunNetcheck
    ));

    core.run_component_tasks();
    clock.advance_to(clock.now() + Duration::from_secs(1));
    core.run_component_tasks();
    let result = core.commit().expect("netcheck refreshed on paused gallery");
    assert!(result.items.iter().any(|item| matches!(
        item, MountItem::Text { text, .. } if text.text.starts_with("未观测到外网连接")
    )));
    for expected in ["0 ms · 优选", "探测超时", "不可达", "未探测"] {
        assert!(
            result.items.iter().any(|item| matches!(
                item,
                MountItem::Text { text, .. } if text.text == expected
            )),
            "expected structured netcheck badge `{expected}`"
        );
    }
    let copy = find_press_node(&result.items, "复制脱敏详情");
    assert!(
        !result
            .items
            .iter()
            .any(|item| matches!(item, MountItem::Delete { id } if *id == resume))
    );
    for _ in 0..2 {
        clock.advance_to(clock.now() + Duration::from_secs(1));
        core.run_component_tasks();
        let _ = core.commit();
    }
    let copied = press(&mut core, copy);
    assert!(copied.iter().any(|item| matches!(
        item,
        MountItem::Command { command: nsh_core::Command::SetClipboard(value), .. }
            if value.contains("采集时间（Unix 毫秒）：1000")
    )));
    assert!(
        ACTIONS
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .try_recv()
            .is_err(),
        "paused netcheck must not resume networking"
    );
}

#[cfg(windows)]
#[test]
fn explorer_selection_replaces_peer_scope_and_keeps_filename_anchor() {
    static WORKER: OnceLock<Worker> = OnceLock::new();
    static ACTIONS: Mutex<Option<UnboundedReceiver<crate::node::Submission>>> = Mutex::new(None);

    #[component]
    fn ExternalFiles() -> impl IntoElement {
        let worker = WORKER.get_or_init(|| {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            *ACTIONS.lock().unwrap() = Some(receiver);
            Worker {
                sender,
                state: Arc::new(Mutex::new(Snapshot::default())),
                #[cfg(feature = "host-runtime")]
                active_client: Default::default(),
            }
        });
        let mut initial = Snapshot {
            stage: Stage::Ready,
            devices: ["First peer", "Second peer"]
                .into_iter()
                .map(|name| node::Device {
                    id: name.to_owned(),
                    display_name: Some(name.to_owned()),
                    own: false,
                    administrator: false,
                })
                .collect(),
            files: shares::Snapshot::for_test(
                false,
                vec!["First peer".into(), "Second peer".into()],
                Vec::new(),
                Vec::new(),
                BTreeMap::new(),
            ),
            ..Default::default()
        };
        initial.files.set_test_selection(shares::SelectionRef {
            id: 40,
            names: vec!["Earlier draft.txt".into()],
        });
        let ui = Ui::new(worker, with_local_member(initial));
        ui.open_files(Some("First peer".into()));
        element::set_interval(Duration::from_secs(1), move || {
            let mut next = ui.state.get_untracked();
            if next.external_share == 0 {
                next.external_share = 1;
            } else {
                next.files.set_test_selection(shares::SelectionRef {
                    id: 41,
                    names: vec!["来自 Explorer.txt".into()],
                });
            }
            ui.apply_snapshot(next);
        });
        ui.screen_region()
    }

    let clock = Clock::manual(SystemTime::UNIX_EPOCH);
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, Size::new(Points(960.0), Points(700.0)));
    core.set_tree_order_tracking(true);
    core.mount_root(&element::Root::of::<ExternalFiles>());
    let scoped = core.commit().expect("peer-scoped files panel");
    assert!(scoped.items.iter().any(|item| matches!(
        item, MountItem::Text { text, .. } if text.text == "文件 · First peer"
    )));
    let old_send = find_press_node(&scoped.items, "发送给 First peer");
    core.run_component_tasks();
    clock.advance_to(clock.now() + Duration::from_secs(1));
    core.run_component_tasks();
    let waiting = core
        .commit()
        .expect("handoff arrived before the new file snapshot");
    assert!(waiting.items.iter().any(|item| matches!(
        item, MountItem::Text { text, .. } if text.text == "正在准备 Explorer 选中的文件…"
    )));
    assert!(waiting.items.iter().any(|item| matches!(
        item, MountItem::Delete { id } | MountItem::Remove { id } if *id == old_send
    )));
    clock.advance_to(clock.now() + Duration::from_secs(1));
    core.run_component_tasks();
    let selected = core.commit().expect("Explorer route and selection mounted");
    let order = selected
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::TreeOrder(order) => Some(order),
            _ => None,
        })
        .expect("mounted tree order");
    let labels = [
        "来自 Explorer.txt",
        "取消选择",
        "发送给 First peer",
        "发送给 Second peer",
    ];
    let positions = labels.map(|label| {
        let id = selected
            .items
            .iter()
            .find_map(|item| match item {
                MountItem::Text { id, text, .. } if text.text == label => Some(id),
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing {label}"));
        order.iter().position(|node| node == id).unwrap()
    });
    assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
    let send = find_press_node(&selected.items, "发送给 Second peer");
    assert!(core.component_event(send, EventKind::Press, &EventPayload::None));
    assert!(
        matches!(ACTIONS.lock().unwrap().as_mut().unwrap().try_recv().unwrap().action,
        Action::Files(shares::Action::Submit { selection: 41, peer }) if peer == "Second peer")
    );
}

#[cfg(feature = "host-runtime")]
static PING_ACTIONS: Mutex<Option<UnboundedReceiver<crate::node::Submission>>> = Mutex::new(None);
#[cfg(feature = "host-runtime")]
static PING_WORKER: OnceLock<Worker> = OnceLock::new();

#[cfg(feature = "host-runtime")]
#[component]
fn LinksPingDuringRefresh() -> impl IntoElement {
    let network = links::tests::test_network(0);
    let peer = links::tests::test_peer(1);
    let peer_id = peer.to_string();
    let initial_links = links::Snapshot::from_test_parts(
        Some(MemberLinks {
            network,
            peers: vec![MemberLink {
                peer,
                display_name: Some("u22sz".into()),
                session: None,
            }],
            member_data_relay_enabled: true,
            member_data_relay_available: true,
        }),
        Some(PathBuf::from("/tmp/miocube/logs/link-test-1.log")),
    );
    let initial = Snapshot {
        stage: Stage::Ready,
        code: "miocube://invite/NEVER_EXPOSE_IN_DIAGNOSTICS".into(),
        devices: vec![
            node::Device {
                id: links::tests::test_peer(0).to_string(),
                display_name: Some("LAPTOP".into()),
                own: true,
                administrator: true,
            },
            node::Device {
                id: peer_id,
                display_name: Some("u22sz".into()),
                own: false,
                administrator: false,
            },
        ],
        administrator: true,
        links: initial_links,
        clipboard: Some(clipboard::Panel::from_test_status(ClipboardStatus {
            capability: clipboard_capability(),
            enabled: true,
            announced: 3,
            received: 2,
            installed: 2,
            served: 1,
            body_bytes: 512,
            rendered: 1,
            failed: 0,
            paste_rate_bytes_per_sec: 0,
            paste_active: false,
            current_formats: vec![Format::PlainUtf8],
            last_error: None,
        })),
        ..Default::default()
    };
    let worker = PING_WORKER.get_or_init(|| {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        *PING_ACTIONS.lock().expect("ping action receiver") = Some(receiver);
        Worker {
            sender,
            state: Arc::new(Mutex::new(Snapshot::default())),
            #[cfg(all(windows, feature = "host-runtime"))]
            active_client: Default::default(),
        }
    });
    let ui = Ui::new(worker, with_local_member(initial));
    ui.developer_debug.set(true);
    ui.navigate(Route::Links);
    let live_sample = LinkThroughputSample {
        mode: LinkThroughputMode::Channel4,
        streams: 4,
        elapsed_ms: 1000,
        interval_ms: 1000,
        interval_bytes: 55_000_000,
        total_bytes: 55_000_000,
        mb_per_sec: 55.0,
        mbps: 440.0,
        avg_mb_per_sec: 55.0,
        avg_mbps: 440.0,
        observation: ThroughputObservation::MemberChannel {
            path_kind: Some(MemberPathKind::Relay),
            rtt_us: Some(42_500),
            lost_packets_delta: Some(1),
            congestion_events_delta: Some(0),
            path_switches: 0,
            current_consecutive_pto: Some(2),
            peak_consecutive_pto: Some(2),
        },
    };
    let probe_result = LinkThroughputResult {
        provenance: miocube_types::host_ipc::ThroughputProvenance::ConfirmedSummary,
        mode: LinkThroughputMode::Channel4,
        streams: 4,
        bytes: 412_000_000,
        elapsed_ms: 5000,
        mb_per_sec: 82.4,
        mbps: 659.2,
        observation: Some(ThroughputObservation::MemberChannel {
            path_kind: Some(MemberPathKind::Direct),
            rtt_us: Some(3_000),
            lost_packets_delta: Some(2),
            congestion_events_delta: Some(1),
            path_switches: 1,
            current_consecutive_pto: Some(0),
            peak_consecutive_pto: Some(2),
        }),
        stop_reason: LinkThroughputStopReason::ManualStop,
        failure: None,
        detail: None,
    };
    let step = signal(0u32);
    element::set_interval(Duration::from_secs(1), move || {
        let next_step = step.get() + 1;
        step.set(next_step);
        ui.state.update(|snapshot| match next_step {
            1 => {
                assert!(snapshot.links.begin_throughput(
                    network,
                    peer,
                    1,
                    LinkThroughputMode::Channel4
                ));
                assert!(snapshot.links.update_throughput(
                    network,
                    peer,
                    1,
                    live_sample.clone()
                ));
                // Ping started -> round 1 completes over Relay path.
                snapshot.links.set_test_ping_running(peer, 1);
                let relay_links = MemberLinks {
                    network,
                    peers: vec![MemberLink {
                        peer,
                        display_name: Some("u22sz".into()),
                        session: Some(MemberLinkSession {
                            id: Some("sess-1".into()),
                            paths: vec![MemberLinkPath {
                                id: "p-relay".into(),
                                kind: MemberPathKind::Relay,
                                selected: true,
                                address_scope: None,
                                relay_via: None,
                                quality: MemberPathQuality {
                                    rtt_us: Some(42_500),
                                    lost_packets: Some(1),
                                },
                            }],
                        }),
                    }],
                    member_data_relay_enabled: true,
                    member_data_relay_available: true,
                };
                let ping1 = MemberPing {
                    request_id: 1,
                    network,
                    session_id: Some("sess-1".into()),
                    acquisition: Some(MemberAcquisition::Started {
                        local_attempt_id: Some(1),
                    }),
                    total_time: Duration::from_millis(54),
                    response_time: Some(Duration::from_millis(42)),
                    failure: None,
                };
                assert!(snapshot.links.apply_ping_round(network, peer, 1, ping1, 1, Some(relay_links)));
            }
            2 => {
                snapshot.links.finish_throughput(network, peer, 1, probe_result.clone());
                // Round 2 upgrades to Direct path and updates RTT synchronously.
                let direct_links = MemberLinks {
                    network,
                    peers: vec![MemberLink {
                        peer,
                        display_name: Some("u22sz".into()),
                        session: Some(MemberLinkSession {
                            id: Some("sess-1".into()),
                            paths: vec![
                                MemberLinkPath {
                                    id: "p-relay".into(),
                                    kind: MemberPathKind::Relay,
                                    selected: false,
                                    address_scope: None,
                                    relay_via: None,
                                    quality: MemberPathQuality {
                                        rtt_us: Some(42_500),
                                        lost_packets: Some(1),
                                    },
                                },
                                MemberLinkPath {
                                    id: "p-direct".into(),
                                    kind: MemberPathKind::Direct,
                                    selected: true,
                                    address_scope: None,
                                    relay_via: None,
                                    quality: MemberPathQuality {
                                        rtt_us: Some(3_200),
                                        lost_packets: Some(0),
                                    },
                                },
                            ],
                        }),
                    }],
                    member_data_relay_enabled: true,
                    member_data_relay_available: true,
                };
                let ping2 = MemberPing {
                    request_id: 2,
                    network,
                    session_id: Some("sess-1".into()),
                    acquisition: Some(MemberAcquisition::Reused),
                    total_time: Duration::from_millis(4),
                    response_time: Some(Duration::from_millis(3)),
                    failure: None,
                };
                assert!(snapshot.links.apply_ping_round(network, peer, 1, ping2, 2, Some(direct_links)));
            }
            3 => {
                assert!(snapshot.links.begin_throughput(
                    network,
                    peer,
                    2,
                    LinkThroughputMode::RawTcp4
                ));
                assert!(snapshot.links.update_throughput(
                    network,
                    peer,
                    2,
                    LinkThroughputSample {
                        mode: LinkThroughputMode::RawTcp4,
                        observation: ThroughputObservation::RawTcp,
                        ..live_sample.clone()
                    },
                ));
                // Round 3 fails with a secret-tainted error; both Links tab and diagnostic strip must redact secrets.
                let current = MemberLinks {
                    network,
                    peers: vec![MemberLink {
                        peer,
                        display_name: Some("u22sz".into()),
                        session: Some(MemberLinkSession {
                            id: Some("sess-1".into()),
                            paths: vec![
                                MemberLinkPath {
                                    id: "p-relay".into(),
                                    kind: MemberPathKind::Relay,
                                    selected: false,
                                    address_scope: None,
                                    relay_via: None,
                                    quality: MemberPathQuality {
                                        rtt_us: Some(42_500),
                                        lost_packets: Some(1),
                                    },
                                },
                                MemberLinkPath {
                                    id: "p-direct".into(),
                                    kind: MemberPathKind::Direct,
                                    selected: true,
                                    address_scope: None,
                                    relay_via: None,
                                    quality: MemberPathQuality {
                                        rtt_us: Some(3_200),
                                        lost_packets: Some(0),
                                    },
                                },
                            ],
                        }),
                    }],
                    member_data_relay_enabled: true,
                    member_data_relay_available: true,
                };
                let ping3 = MemberPing {
                    request_id: 3,
                    network,
                    session_id: Some("sess-1".into()),
                    acquisition: Some(MemberAcquisition::Reused),
                    total_time: Duration::from_millis(500),
                    response_time: None,
                    failure: Some(MemberPingFailure {
                        stage: MemberPingStage::Response,
                        reason: "timeout token=SECRET_XYZ Authorization: Bearer SPACED_SECRET miocube://invite/LEAK".into(),
                    }),
                };
                assert!(snapshot.links.apply_ping_round(network, peer, 1, ping3, 3, Some(current)));
            }
            4 => {
                assert!(snapshot.links.cancel_throughput(network, peer));
                // A completion queued just before Stop must not replace the stopped state.
                snapshot.links.finish_throughput(network, peer, 2, probe_result.clone());
            }
            5 => {
                assert!(snapshot.links.begin_throughput(
                    network,
                    peer,
                    3,
                    LinkThroughputMode::RawTcp1
                ));
                snapshot.links.finish_throughput(
                    network,
                    peer,
                    3,
                    LinkThroughputResult {
                        mode: LinkThroughputMode::RawTcp1,
                        streams: 1,
                        observation: None,
                        provenance: miocube_types::host_ipc::ThroughputProvenance::NoSample,
                        stop_reason: LinkThroughputStopReason::Failed,
                        failure: Some(LinkThroughputFailure::TcpUnreachable),
                        detail: Some("直连裸 TCP 端口不可达（192.0.2.10:4433: connection refused）".into()),
                        ..probe_result.clone()
                    },
                );
            }
            6..=11 => {
                // Exercise both live and final states while the separate Ping
                // panel still has measured QUIC statistics.
                let (run, mode) = match next_step {
                    6 | 7 => (4, LinkThroughputMode::RawTcp1),
                    8 | 9 => (5, LinkThroughputMode::Channel1),
                    _ => (6, LinkThroughputMode::RawTcp4),
                };
                if next_step % 2 == 0 {
                    assert!(snapshot.links.begin_throughput(network, peer, run, mode));
                    let observation = if mode.is_raw_tcp() {
                        ThroughputObservation::RawTcp
                    } else {
                        ThroughputObservation::MemberChannel {
                            path_kind: Some(MemberPathKind::Direct),
                            rtt_us: None,
                            lost_packets_delta: None,
                            congestion_events_delta: None,
                            path_switches: 0,
                            current_consecutive_pto: Some(0),
                            peak_consecutive_pto: Some(0),
                        }
                    };
                    assert!(snapshot.links.update_throughput(
                        network,
                        peer,
                        run,
                        LinkThroughputSample {
                            mode,
                            streams: mode.streams(),
                            observation,
                            ..live_sample.clone()
                        },
                    ));
                } else {
                    let observation = if mode.is_raw_tcp() {
                        Some(ThroughputObservation::RawTcp)
                    } else {
                        probe_result.observation
                    };
                    snapshot.links.finish_throughput(
                        network,
                        peer,
                        run,
                        LinkThroughputResult {
                            mode,
                            streams: mode.streams(),
                            observation,
                            stop_reason: LinkThroughputStopReason::Completed,
                            ..probe_result.clone()
                        },
                    );
                }
            }
            _ => {}
        });
    });

    view().child(ui.screen_region()).child(text(move || {
        let message = ui.message.get();
        if message.is_empty() {
            ui.state.with(|state| state.message.clone())
        } else {
            message
        }
    }))
}

#[cfg(feature = "host-runtime")]
#[test]
fn ping_and_throughput_refresh_links_without_remounting_controls() {
    let clock = Clock::manual(SystemTime::UNIX_EPOCH);
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(720.0)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<LinksPingDuringRefresh>());
    let initial = core.commit().expect("links screen mounted");

    let diag_btn = find_press_node(&initial.items, "打开自诊断");
    let relay_btn = find_press_node(&initial.items, "成员数据中继已开启 · 关闭");
    let ping_btn = find_press_node(&initial.items, "Ping");
    let back_settings_btn = find_press_node(&initial.items, "← 返回设置");
    let settings_btn = find_accessible_view(&initial.items, "设置");
    let [ch1, ch4, tcp1, tcp4] = ["通道 1流", "通道 4流", "裸TCP 1流", "裸TCP 4流"]
        .map(|label| find_press_node(&initial.items, label));
    let preserved = [
        diag_btn,
        relay_btn,
        ping_btn,
        back_settings_btn,
        settings_btn,
        ch1,
        ch4,
        tcp1,
        tcp4,
    ];
    assert!(core.component_event(ch4, EventKind::Press, &EventPayload::None));
    assert!(matches!(
        PING_ACTIONS
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .try_recv()
            .unwrap()
            .action,
        Action::StartThroughput(_, _, LinkThroughputMode::Channel4)
    ));

    // Clicking Ping emits StartPing action for the peer.
    assert!(core.component_event(ping_btn, EventKind::Press, &EventPayload::None));
    {
        let mut rx_guard = PING_ACTIONS.lock().expect("ping action receiver");
        let rx = rx_guard.as_mut().expect("receiver present");
        let action = rx.try_recv().expect("StartPing action emitted").action;
        assert!(matches!(action, Action::StartPing(_, _)));
    }

    // Round 1: Relay path + RTT 42.5 ms appear immediately on both Links tab and diagnostic strip.
    core.run_component_tasks();
    clock.advance_to(clock.now() + Duration::from_secs(1));
    core.run_component_tasks();
    let round1 = core.commit().expect("round 1 applied");
    assert!(round1.items.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. }
            if text.text == "测速中(通道 4流)：55.0 MB/s (440.0 Mb/s) · 1.0s · 55.0 MB · QUIC 会话（中继） · RTT 42.5 ms · 丢包 +1 · 拥塞 +0 · 切路 0 次 · 连续 PTO 2（峰值 2）"
    )));
    assert!(
        !round1
            .items
            .iter()
            .any(|item| matches!(item, MountItem::Delete { id } if preserved.contains(id))),
        "round 1 ping refresh deleted unchanged controls"
    );
    assert!(round1.items.iter().any(|item| match item {
        MountItem::AccessibilityLabel { id, label } =>
            *id == ping_btn && label.as_deref() == Some("停止 Ping"),
        MountItem::ViewProps { id, props, .. } =>
            *id == ping_btn && props.accessibility.label.as_deref() == Some("停止 Ping"),
        _ => false,
    }));
    for button in [ch1, ch4, tcp1, tcp4] {
        assert!(round1.items.iter().any(|item| matches!(
            item, MountItem::ViewProps { id, props, .. }
                if *id == button && props.accessibility.state.disabled
        )));
    }
    assert!(round1.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text.contains("1 条会话 · 1 条数据路径 · 当前选中中继 · RTT 42.5 ms"))
    }));
    assert!(round1.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text.contains("链路：会话 1/1 ·") && text.text.contains("中继 · RTT 42.5 ms · 丢包 1 包"))
    }));
    assert!(round1.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text.contains("Ping #1 成功 · 新建会话"))
    }));

    // Click "展开路径" before Round 2 to verify expanded paths stay live and control is retained.
    let expand_btn = find_press_node(&round1.items, "展开路径");
    assert!(core.component_event(expand_btn, EventKind::Press, &EventPayload::None));
    let expanded = core.commit().expect("paths expanded");
    assert!(expanded.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text.contains("路径 p-relay · 中继 · 已选中 · RTT 42.5 ms · 累计丢包 1 包"))
    }));
    assert!(!expanded.items.iter().any(|item| matches!(
        item, MountItem::Delete { id } if *id == expand_btn
    )));
    assert!(expanded.items.iter().any(|item| matches!(
        item, MountItem::Text { text, .. } if text.text == "收起路径"
    )));

    // Round 2: Direct upgrade + RTT 3.2 ms refresh synchronously without deleting any control.
    clock.advance_to(clock.now() + Duration::from_secs(1));
    core.run_component_tasks();
    let round2 = core.commit().expect("round 2 applied");
    assert!(round2.items.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. }
            if text.text == "测速(通道 4流)：82.4 MB/s (659.2 Mb/s) · 5.0s · 412.0 MB · QUIC 会话（直连） · RTT 3.0 ms · 丢包 +2 · 拥塞 +1 · 切路 1 次 · 连续 PTO 0（峰值 2） · 已手动停止 · 最终汇总已确认"
    )));
    assert!(
        !round2.items.iter().any(|item| {
            matches!(item, MountItem::Delete { id } if preserved.contains(id) || *id == expand_btn)
        }),
        "round 2 ping refresh deleted unchanged controls"
    );
    assert!(round2.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text.contains("1 条会话 · 2 条数据路径 · 当前选中直连 · RTT 3.2 ms"))
    }));
    assert!(round2.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text.contains("路径 p-direct · 直连 · 已选中 · RTT 3.2 ms · 累计丢包 0 包"))
    }));
    assert!(round2.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text.contains("链路：会话 1/1 ·") && text.text.contains("直连 · RTT 3.2 ms · 丢包 0 包"))
    }));
    assert!(core.component_event(tcp1, EventKind::Press, &EventPayload::None));
    assert!(matches!(
        PING_ACTIONS
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .try_recv()
            .unwrap()
            .action,
        Action::StartThroughput(_, _, LinkThroughputMode::RawTcp1)
    ));

    // Round 3: Failure updates both diagnostic error line AND Links Ping row with all secrets redacted.
    clock.advance_to(clock.now() + Duration::from_secs(1));
    core.run_component_tasks();
    let round3 = core.commit().expect("round 3 applied");
    assert!(round3.items.iter().any(
        |item| matches!(item, MountItem::Text { text, .. } if text.text == "测速中(裸TCP 4流)：55.0 MB/s (440.0 Mb/s) · 1.0s · 55.0 MB · TCP 直连基线")
    ));
    let error_line = round3
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Text { text, .. } if text.text.starts_with("Ping #3 失败") => {
                Some(text.text.as_str())
            }
            _ => None,
        })
        .expect("links ping error line updated");
    assert!(error_line.contains("等待响应"));
    assert!(error_line.contains("token=[已隐藏]"));
    assert!(error_line.contains("Authorization: [已隐藏]"));
    assert!(error_line.contains("[已隐藏链接]"));
    for item in &round3.items {
        if let MountItem::Text { text, .. } = item {
            for forbidden in ["SECRET_XYZ", "SPACED_SECRET", "LEAK"] {
                assert!(
                    !text.text.contains(forbidden),
                    "secret `{forbidden}` leaked into UI text: {}",
                    text.text
                );
            }
        }
    }

    // Clicking the same Ping button (now labeled "停止 Ping") emits StopPing.
    assert!(core.component_event(ping_btn, EventKind::Press, &EventPayload::None));
    {
        let mut rx_guard = PING_ACTIONS.lock().expect("ping action receiver");
        let rx = rx_guard.as_mut().expect("receiver present");
        let action = rx.try_recv().expect("StopPing action emitted").action;
        assert!(matches!(action, Action::StopPing(_, _)));
    }

    let stop = find_press_node(&round3.items, "停止测速");
    assert!(core.component_event(stop, EventKind::Press, &EventPayload::None));
    assert!(matches!(
        PING_ACTIONS
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .try_recv()
            .unwrap()
            .action,
        Action::StopThroughput(_, _)
    ));
    for expected in [
        "测速(裸TCP 4流)已停止 · 55.0 MB/s (440.0 Mb/s) · 1.0s · 55.0 MB · TCP 直连基线 · 最后采样 · 最终汇总未确认",
        "测速(裸TCP 1流)失败：直连裸 TCP 端口不可达（192.0.2.10:4433: connection refused） · 无实收样本",
        "测速中(裸TCP 1流)：55.0 MB/s (440.0 Mb/s) · 1.0s · 55.0 MB · TCP 直连基线",
        "测速(裸TCP 1流)：82.4 MB/s (659.2 Mb/s) · 5.0s · 412.0 MB · TCP 直连基线 · 最终汇总已确认",
        "测速中(通道 1流)：55.0 MB/s (440.0 Mb/s) · 1.0s · 55.0 MB · QUIC 会话（直连） · RTT — · 丢包 — · 拥塞 — · 切路 0 次 · 连续 PTO 0（峰值 0）",
        "测速(通道 1流)：82.4 MB/s (659.2 Mb/s) · 5.0s · 412.0 MB · QUIC 会话（直连） · RTT 3.0 ms · 丢包 +2 · 拥塞 +1 · 切路 1 次 · 连续 PTO 0（峰值 2） · 最终汇总已确认",
        "测速中(裸TCP 4流)：55.0 MB/s (440.0 Mb/s) · 1.0s · 55.0 MB · TCP 直连基线",
        "测速(裸TCP 4流)：82.4 MB/s (659.2 Mb/s) · 5.0s · 412.0 MB · TCP 直连基线 · 最终汇总已确认",
    ] {
        clock.advance_to(clock.now() + Duration::from_secs(1));
        core.run_component_tasks();
        let change = core.commit().expect("throughput changed");
        assert!(
            change
                .items
                .iter()
                .any(|item| matches!(item, MountItem::Text { text, .. } if text.text == expected))
        );
        assert!(
            !change
                .items
                .iter()
                .any(|item| matches!(item, MountItem::Delete { id } if preserved.contains(id)))
        );
    }

    // The diagnostic strip stays mounted through Links → Settings → Settings overlay.
    assert!(core.component_event(back_settings_btn, EventKind::Press, &EventPayload::None));
    let on_settings = core.commit().expect("switched to settings");
    assert!(
        !on_settings
            .items
            .iter()
            .any(|item| matches!(item, MountItem::Delete { id } if *id == diag_btn)),
        "route switch must keep cross-tab diagnostic strip mounted"
    );

    assert!(core.component_event(settings_btn, EventKind::Press, &EventPayload::None));
    let on_sheet = core.commit().expect("opened settings sheet");
    assert!(on_sheet.items.iter().any(|item| matches!(
        item, MountItem::Text { text, .. } if text.text == "安全、备份与退出网络"
    )));
    assert!(
        !on_sheet
            .items
            .iter()
            .any(|item| matches!(item, MountItem::Delete { id } | MountItem::Remove { id } if *id == diag_btn)),
        "overlay open must keep cross-tab diagnostic strip mounted"
    );

    // Opening self-diagnostics keeps L1 plain-language and exposes redacted details in L2 drawer.
    let diag = press(&mut core, diag_btn);
    let details = press(&mut core, find_press_node(&diag, "技术参数"));
    let diag_error = details
        .iter()
        .find_map(|item| match item {
            MountItem::Text { text, .. } if text.text.contains("Ping #3 等待响应") => {
                Some(text.text.as_str())
            }
            _ => None,
        })
        .expect("self-diagnostics error issue updated in L2 technical drawer");
    assert!(diag_error.contains("token=[已隐藏]"));
    assert!(diag_error.contains("Authorization: [已隐藏]"));
    assert!(diag_error.contains("[已隐藏链接]"));
    for forbidden in ["SECRET_XYZ", "SPACED_SECRET", "LEAK"] {
        assert!(!diag_error.contains(forbidden), "{diag_error}");
    }
    let copy_btn = find_press_node(&details, "复制脱敏摘要");
    assert!(core.component_event(copy_btn, EventKind::Press, &EventPayload::None));
    let copied = core.commit().expect("copied diagnostic summary");
    assert!(copied.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "已复制脱敏排障摘要")
    }));
    let clipboard_cmd = copied
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Command { command, .. } => {
                let debug = format!("{command:?}");
                debug.contains("MioCube 诊断摘要").then_some(debug)
            }
            _ => None,
        })
        .expect("clipboard write command emitted");
    assert!(clipboard_cmd.contains("直连 · RTT 3.2 ms · 丢包 0 包"));
    assert!(!clipboard_cmd.contains("NEVER_EXPOSE_IN_DIAGNOSTICS"));
    assert!(!clipboard_cmd.contains("SECRET_XYZ"));
    assert!(!clipboard_cmd.contains("SPACED_SECRET"));
    assert!(!clipboard_cmd.contains("LEAK"));
}

#[cfg(feature = "host-runtime")]
#[test]
fn copied_diagnostics_redact_peer_display_names_on_both_link_lines() {
    let peer = links::tests::test_peer(1);
    let name = r"Office C:\Users\private-fixture /home/private-fixture token=PEER_TOKEN";
    let snapshot = Snapshot {
        devices: vec![node::Device {
            id: peer.to_string(),
            display_name: Some(name.into()),
            own: false,
            administrator: false,
        }],
        links: links::Snapshot::from_test_parts(
            Some(MemberLinks {
                network: links::tests::test_network(0),
                peers: vec![MemberLink {
                    peer,
                    display_name: Some(name.into()),
                    session: Some(MemberLinkSession {
                        id: None,
                        paths: vec![],
                    }),
                }],
                member_data_relay_enabled: true,
                member_data_relay_available: true,
            }),
            None,
        ),
        ..Default::default()
    };
    let text = diagnostics::Summary::from_snapshot(&snapshot).to_clipboard_text();
    let redacted = "Office [本地路径] [本地路径] token=[已隐藏]";
    assert!(text.contains(&format!("链路：会话 1/1 · {redacted}")));
    assert!(text.contains(&format!("- {redacted} · 1 会话")));
    assert!(!text.contains("private-fixture"));
    assert!(!text.contains("PEER_TOKEN"));
}

#[cfg(feature = "host-runtime")]
static FILES_ACTIONS: Mutex<Option<UnboundedReceiver<crate::node::Submission>>> = Mutex::new(None);
#[cfg(feature = "host-runtime")]
static FILES_WORKER: OnceLock<Worker> = OnceLock::new();

#[cfg(not(feature = "host-runtime"))]
use miocube_types::{
    files::FileError,
    host_ipc::{FileStateDto as FileState, FileTaskStatusDto as FileTaskStatus},
};

fn make_file_task(
    id: &str,
    direction: &str,
    peer: &str,
    name: &str,
    directory: bool,
    state: FileState,
    bytes: u64,
    size: u64,
    local_path: Option<&str>,
    error: Option<FileError>,
) -> FileTaskStatus {
    FileTaskStatus {
        id: id.into(),
        direction: direction.into(),
        peer: peer.into(),
        name: name.into(),
        directory,
        size,
        bytes,
        state,
        attempts: 1,
        resumed_bytes: 0,
        receipt: None,
        local_path: local_path.map(PathBuf::from),
        error,
        can_check_saved: false,
        transport: None,
    }
}

#[cfg(feature = "host-runtime")]
#[component]
fn FilesWorkbenchDuringRefresh() -> impl IntoElement {
    let network = links::tests::test_network(2);
    let local = links::tests::test_peer(10);
    let peer = links::tests::test_peer(11);
    let peer_id = peer.to_string();

    let relay_links = links::Snapshot::from_test_parts(
        Some(MemberLinks {
            network,
            peers: vec![MemberLink {
                peer,
                display_name: Some("u22sz".into()),
                session: Some(MemberLinkSession {
                    id: Some("sess-files-1".into()),
                    paths: vec![MemberLinkPath {
                        id: "p-relay".into(),
                        kind: MemberPathKind::Relay,
                        selected: true,
                        address_scope: None,
                        relay_via: None,
                        quality: MemberPathQuality {
                            rtt_us: Some(48_000),
                            lost_packets: Some(0),
                        },
                    }],
                }),
            }],
            member_data_relay_enabled: true,
            member_data_relay_available: true,
        }),
        None,
    );

    let initial_shares = vec![FileShareStatus {
        id: 1,
        peer: peer_id.clone(),
        items: vec![FileShareItem {
            entry_id: 1,
            task_id: "send-active".into(),
            name: "video.bin".into(),
            size: 4096,
            directory: false,
            outcome: FileShareItemOutcome::Task {
                status: Box::new(make_file_task(
                    "send-active",
                    "send",
                    &peer_id,
                    "video.bin",
                    false,
                    FileState::Transferring,
                    1024,
                    4096,
                    None,
                    None,
                )),
            },
        }],
    }];
    let initial_tasks = vec![
        make_file_task(
            "send-paused",
            "send",
            &peer_id,
            "bundle.tar",
            false,
            FileState::Paused,
            2048,
            8192,
            None,
            Some(FileError::Interrupted),
        ),
        make_file_task(
            "recv-paused",
            "receive",
            &peer_id,
            "partial.dat",
            false,
            FileState::Paused,
            512,
            4096,
            Some("/tmp/downloads/.partial.dat.part"),
            None,
        ),
        make_file_task(
            "recv-file-done",
            "receive",
            &peer_id,
            "report.pdf",
            false,
            FileState::Complete,
            4096,
            4096,
            Some("/tmp/downloads/report.pdf"),
            None,
        ),
        make_file_task(
            "recv-dir-done",
            "receive",
            &peer_id,
            "project-tree",
            true,
            FileState::Complete,
            8192,
            8192,
            Some("/tmp/downloads/project-tree"),
            None,
        ),
    ];
    let mut initial_rates = BTreeMap::new();
    initial_rates.insert("send-active".into(), 1_572_864); // 1.50 MB/s

    let initial = Snapshot {
        stage: Stage::Ready,
        code: "miocube://invite/FILES_NEVER_LEAK".into(),
        devices: vec![
            node::Device {
                id: local.to_string(),
                display_name: Some("LAPTOP".into()),
                own: true,
                administrator: true,
            },
            node::Device {
                id: peer_id.clone(),
                display_name: Some("u22sz".into()),
                own: false,
                administrator: false,
            },
        ],
        administrator: true,
        links: relay_links,
        files: shares::Snapshot::for_test(
            true,
            vec![peer_id.clone()],
            initial_shares,
            initial_tasks,
            initial_rates,
        ),
        ..Default::default()
    };

    let worker = FILES_WORKER.get_or_init(|| {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        *FILES_ACTIONS.lock().expect("files action receiver") = Some(receiver);
        Worker {
            sender,
            state: Arc::new(Mutex::new(Snapshot::default())),
            #[cfg(all(windows, feature = "host-runtime"))]
            active_client: Default::default(),
        }
    });
    let ui = Ui::new(worker, with_local_member(initial));
    ui.developer_debug.set(true);
    ui.navigate(Route::Files(None));

    let step = signal(0u32);
    let peer_for_ticks = peer_id.clone();
    element::set_interval(Duration::from_secs(2), move || {
        let next_step = step.get() + 1;
        step.set(next_step);
        ui.state.update(|snapshot| match next_step {
            1 => {
                // Progress advances, rate changes, and link upgrades from Relay to Direct.
                snapshot.links = links::Snapshot::from_test_parts(
                    Some(MemberLinks {
                        network,
                        peers: vec![MemberLink {
                            peer,
                            display_name: Some("u22sz".into()),
                            session: Some(MemberLinkSession {
                                id: Some("sess-files-1".into()),
                                paths: vec![MemberLinkPath {
                                    id: "p-direct".into(),
                                    kind: MemberPathKind::Direct,
                                    selected: true,
                                    address_scope: None,
                                    relay_via: None,
                                    quality: MemberPathQuality {
                                        rtt_us: Some(3_500),
                                        lost_packets: Some(0),
                                    },
                                }],
                            }),
                        }],
                        member_data_relay_enabled: true,
                        member_data_relay_available: true,
                    }),
                    None,
                );
                let shares = vec![FileShareStatus {
                    id: 1,
                    peer: peer_for_ticks.clone(),
                    items: vec![FileShareItem {
                        entry_id: 1,
                        task_id: "send-active".into(),
                        name: "video.bin".into(),
                        size: 4096,
                        directory: false,
                        outcome: FileShareItemOutcome::Task {
                            status: Box::new(make_file_task(
                                "send-active",
                                "send",
                                &peer_for_ticks,
                                "video.bin",
                                false,
                                FileState::Transferring,
                                3072,
                                4096,
                                None,
                                None,
                            )),
                        },
                    }],
                }];
                let tasks = vec![
                    make_file_task(
                        "send-paused",
                        "send",
                        &peer_for_ticks,
                        "bundle.tar",
                        false,
                        FileState::Paused,
                        2048,
                        8192,
                        None,
                        Some(FileError::Interrupted),
                    ),
                    make_file_task(
                        "recv-paused",
                        "receive",
                        &peer_for_ticks,
                        "partial.dat",
                        false,
                        FileState::Paused,
                        512,
                        4096,
                        Some("/tmp/downloads/.partial.dat.part"),
                        None,
                    ),
                    make_file_task(
                        "recv-file-done",
                        "receive",
                        &peer_for_ticks,
                        "report.pdf",
                        false,
                        FileState::Complete,
                        4096,
                        4096,
                        Some("/tmp/downloads/report.pdf"),
                        None,
                    ),
                    make_file_task(
                        "recv-dir-done",
                        "receive",
                        &peer_for_ticks,
                        "project-tree",
                        true,
                        FileState::Complete,
                        8192,
                        8192,
                        Some("/tmp/downloads/project-tree"),
                        None,
                    ),
                ];
                let mut rates = BTreeMap::new();
                rates.insert("send-active".into(), 2_621_440); // 2.50 MB/s
                let mut next_files = shares::Snapshot::for_test(
                    true,
                    vec![peer_for_ticks.clone()],
                    shares,
                    tasks,
                    rates,
                );
                next_files.sync_error_from(&snapshot.files);
                snapshot.files = next_files;
            }
            2 => {
                // Receiver cleared partial and sender pressed Continue -> RestartRequired.
                let shares = vec![FileShareStatus {
                    id: 1,
                    peer: peer_for_ticks.clone(),
                    items: vec![FileShareItem {
                        entry_id: 1,
                        task_id: "send-active".into(),
                        name: "video.bin".into(),
                        size: 4096,
                        directory: false,
                        outcome: FileShareItemOutcome::Task {
                            status: Box::new(make_file_task(
                                "send-active",
                                "send",
                                &peer_for_ticks,
                                "video.bin",
                                false,
                                FileState::Transferring,
                                3584,
                                4096,
                                None,
                                None,
                            )),
                        },
                    }],
                }];
                let tasks = vec![
                    make_file_task(
                        "send-paused",
                        "send",
                        &peer_for_ticks,
                        "bundle.tar",
                        false,
                        FileState::Paused,
                        2048,
                        8192,
                        None,
                        Some(FileError::RestartRequired),
                    ),
                    make_file_task(
                        "recv-paused",
                        "receive",
                        &peer_for_ticks,
                        "partial.dat",
                        false,
                        FileState::Paused,
                        512,
                        4096,
                        Some("/tmp/downloads/.partial.dat.part"),
                        None,
                    ),
                    make_file_task(
                        "recv-file-done",
                        "receive",
                        &peer_for_ticks,
                        "report.pdf",
                        false,
                        FileState::Complete,
                        4096,
                        4096,
                        Some("/tmp/downloads/report.pdf"),
                        None,
                    ),
                    make_file_task(
                        "recv-dir-done",
                        "receive",
                        &peer_for_ticks,
                        "project-tree",
                        true,
                        FileState::Complete,
                        8192,
                        8192,
                        Some("/tmp/downloads/project-tree"),
                        None,
                    ),
                ];
                let mut rates = BTreeMap::new();
                rates.insert("send-active".into(), 2_621_440);
                let mut next_files = shares::Snapshot::for_test(
                    true,
                    vec![peer_for_ticks.clone()],
                    shares,
                    tasks,
                    rates,
                );
                next_files.sync_error_from(&snapshot.files);
                snapshot.files = next_files;
            }
            3 => {
                // Secret-tainted InvalidSource detail must be sanitized everywhere.
                let shares = vec![FileShareStatus {
                    id: 1,
                    peer: peer_for_ticks.clone(),
                    items: vec![FileShareItem {
                        entry_id: 1,
                        task_id: "send-invalid".into(),
                        name: "bad.bin".into(),
                        size: 0,
                        directory: false,
                        outcome: FileShareItemOutcome::InvalidSource {
                            detail:
                                "open failed token=SECRET_FILE_TOK miocube://invite/SECRET_INVITE"
                                    .into(),
                        },
                    }],
                }];
                let tasks = vec![
                    make_file_task(
                        "recv-file-done",
                        "receive",
                        &peer_for_ticks,
                        "report.pdf",
                        false,
                        FileState::Complete,
                        4096,
                        4096,
                        Some("/tmp/downloads/report.pdf"),
                        None,
                    ),
                    make_file_task(
                        "recv-dir-done",
                        "receive",
                        &peer_for_ticks,
                        "project-tree",
                        true,
                        FileState::Complete,
                        8192,
                        8192,
                        Some("/tmp/downloads/project-tree"),
                        None,
                    ),
                ];
                let mut next_files = shares::Snapshot::for_test(
                    true,
                    vec![peer_for_ticks.clone()],
                    shares,
                    tasks,
                    BTreeMap::new(),
                );
                next_files.sync_error_from(&snapshot.files);
                snapshot.files = next_files;
            }
            _ => {}
        });
    });

    view()
        .flex_col()
        .flex_1()
        .min_h(px(0.0))
        .child(ui.screen_region())
        .child(text(move || {
            let message = ui.message.get();
            if message.is_empty() {
                ui.state.with(|state| state.message.clone())
            } else {
                message
            }
        }))
}

#[cfg(feature = "host-runtime")]
#[test]
fn files_workbench_keeps_controls_across_ticks_and_surfaces_live_diagnostics() {
    let clock = Clock::manual(SystemTime::UNIX_EPOCH);
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(960.0)));
    core.mount_root(&element::Root::of::<FilesWorkbenchDuringRefresh>());
    let mut initial = core.commit().expect("files workbench mounted");

    // Diagnostics are mounted before scrolling through the transfer history.
    assert!(initial.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "文件传输诊断 · 接收：开 · 活动 1 / 总 5 · 速率 1.50 MB/s")
    }));
    assert!(initial.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "传输路径：u22sz 中继 48.0 ms")
    }));

    // Include offscreen history rows when checking their controls across ticks.
    core.set_content_culling(false);
    if let Some(history) = core.commit() {
        initial.items.extend(history.items);
    }
    assert!(initial.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "传输中 · 1024 / 4096 字节 · 1.50 MB/s · 中继 48.0 ms")
    }));

    // Completed file task exposes BOTH "打开文件" and "打开所在目录";
    // completed directory task exposes BOTH "打开文件夹" and "打开所在目录".
    let open_file_btn = find_press_node(&initial.items, "打开文件");
    let open_dir_btn = find_press_node(&initial.items, "打开文件夹");
    let open_parent_btns = find_all_press_nodes(&initial.items, "打开所在目录");
    assert_eq!(
        open_parent_btns.len(),
        2,
        "both completed file and completed directory tasks must render 打开所在目录"
    );

    let select_files_btn = find_press_node(&initial.items, "选择文件…");
    let select_folders_btn = find_press_node(&initial.items, "选择文件夹…");
    let select_recv_folder_btn = find_press_node(&initial.items, "选择接收文件夹…");
    let continue_btn = find_press_node(&initial.items, "继续");
    let abandon_btn = find_press_node(&initial.items, "放弃");
    let clear_partial_btn = find_press_node(&initial.items, "清理半文件");
    let diag_btn = find_press_node(&initial.items, "打开自诊断");
    let diag = press(&mut core, diag_btn);
    assert!(matches!(
        FILES_ACTIONS
            .lock()
            .expect("files action receiver")
            .as_mut()
            .expect("receiver present")
            .try_recv()
            .expect("RunNetcheck action")
            .action,
        Action::RunNetcheck
    ));
    let diag_details = press(&mut core, find_press_node(&diag, "技术参数"));
    assert!(diag_details.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text.contains("文件 开(活动 1/总 5 · 1.50 MB/s)"))
    }));
    let copy_diag_btn = find_press_node(&diag_details, "复制脱敏摘要");

    let preserved_tick1 = [
        select_files_btn,
        select_folders_btn,
        select_recv_folder_btn,
        continue_btn,
        abandon_btn,
        clear_partial_btn,
        open_file_btn,
        open_dir_btn,
        open_parent_btns[0],
        open_parent_btns[1],
        diag_btn,
        copy_diag_btn,
    ];

    // Tick 1 (+2s): progress, rate, and route update from Relay to Direct without recreating controls.
    core.run_component_tasks();
    clock.advance_to(clock.now() + Duration::from_secs(2));
    core.run_component_tasks();
    let tick1 = core.commit().expect("tick 1 applied");
    assert!(
        !tick1
            .items
            .iter()
            .any(|item| matches!(item, MountItem::Delete { id } if preserved_tick1.contains(id))),
        "2-second progress/rate/RTT refresh deleted unchanged interactive controls"
    );
    assert!(tick1.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "传输中 · 3072 / 4096 字节 · 2.50 MB/s · 直连 3.5 ms")
    }));
    assert!(tick1.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "文件传输诊断 · 接收：开 · 活动 1 / 总 5 · 速率 2.50 MB/s")
    }));
    assert!(tick1.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "传输路径：u22sz 直连 3.5 ms")
    }));
    assert!(tick1.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text.contains("文件 开(活动 1/总 5 · 2.50 MB/s)"))
    }));

    // Original press nodes remain interactive after refresh and emit exact actions.
    assert!(core.component_event(continue_btn, EventKind::Press, &EventPayload::None));
    assert!(core.component_event(abandon_btn, EventKind::Press, &EventPayload::None));
    assert!(core.component_event(clear_partial_btn, EventKind::Press, &EventPayload::None));
    {
        let mut rx_guard = FILES_ACTIONS.lock().expect("files action receiver");
        let rx = rx_guard.as_mut().expect("receiver present");
        assert!(matches!(
            rx.try_recv().expect("Continue action").action,
            Action::Files(shares::Action::Continue { ref task, source: None }) if task == "send-paused"
        ));
        assert!(matches!(
            rx.try_recv().expect("Abandon action").action,
            Action::Files(shares::Action::Abandon(ref task)) if task == "send-paused"
        ));
        assert!(matches!(
            rx.try_recv().expect("ClearPartial action").action,
            Action::Files(shares::Action::ClearPartial(ref task)) if task == "recv-paused"
        ));
    }

    // Tick 2 (+2s): RestartRequired after receiver ClearPartial + sender Continue.
    clock.advance_to(clock.now() + Duration::from_secs(2));
    core.run_component_tasks();
    let tick2 = core.commit().expect("tick 2 applied");
    assert!(tick2.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "接收端已清理半文件。请从头发送。")
    }));
    assert!(tick2.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "最近文件错误：接收端已清理半文件。请从头发送。")
    }));
    assert!(
        tick2
            .items
            .iter()
            .filter(|item| matches!(
                item,
                MountItem::Text { text, .. } if text.text == "接收端已清理半文件。请从头发送。"
            ))
            .count()
            >= 2,
        "both file task row and self-diagnostics issue must surface RestartRequired"
    );
    // Continue button is removed once RestartRequired is reported, while unrelated controls stay alive.
    assert!(
        tick2
            .items
            .iter()
            .any(|item| matches!(item, MountItem::Delete { id } if *id == continue_btn)),
        "Continue button must disappear after RestartRequired"
    );
    let still_preserved = [
        select_files_btn,
        select_folders_btn,
        select_recv_folder_btn,
        abandon_btn,
        clear_partial_btn,
        open_file_btn,
        open_dir_btn,
        open_parent_btns[0],
        open_parent_btns[1],
        diag_btn,
        copy_diag_btn,
    ];
    assert!(
        !tick2
            .items
            .iter()
            .any(|item| matches!(item, MountItem::Delete { id } if still_preserved.contains(id))),
        "RestartRequired transition deleted unrelated controls"
    );

    // Tick 3 (+2s): secret-tainted file failure is sanitized in both panel and diagnostic summary.
    clock.advance_to(clock.now() + Duration::from_secs(2));
    core.run_component_tasks();
    let tick3 = core.commit().expect("tick 3 applied");
    assert!(tick3.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text.contains("最近文件错误：源文件不可读 · open failed token=[已隐藏] [已隐藏链接]"))
    }));
    for item in &tick3.items {
        if let MountItem::Text { text, .. } = item {
            for forbidden in ["SECRET_FILE_TOK", "SECRET_INVITE", "FILES_NEVER_LEAK"] {
                assert!(
                    !text.text.contains(forbidden),
                    "secret `{forbidden}` leaked into UI text: {}",
                    text.text
                );
            }
        }
    }
    assert!(core.component_event(copy_diag_btn, EventKind::Press, &EventPayload::None));
    let copied = core.commit().expect("copied files diagnostic summary");
    let clipboard_cmd = copied
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Command { command, .. } => {
                let debug = format!("{command:?}");
                debug.contains("MioCube 诊断摘要").then_some(debug)
            }
            _ => None,
        })
        .expect("clipboard summary command");
    assert!(clipboard_cmd.contains("token=[已隐藏]"));
    assert!(!clipboard_cmd.contains("SECRET_FILE_TOK"));
    assert!(!clipboard_cmd.contains("SECRET_INVITE"));
    assert!(!clipboard_cmd.contains("FILES_NEVER_LEAK"));
}

#[cfg(feature = "host-runtime")]
#[component]
fn FilesErrorRecencyDuringRefresh() -> impl IntoElement {
    let local = links::tests::test_peer(20);
    let peer = links::tests::test_peer(21);
    let peer_id = peer.to_string();

    let old_paused = make_file_task(
        "old-persisted-paused",
        "send",
        &peer_id,
        "legacy.bin",
        false,
        FileState::Paused,
        512,
        4096,
        None,
        Some(FileError::Interrupted),
    );
    let initial = Snapshot {
        stage: Stage::Ready,
        devices: vec![
            node::Device {
                id: local.to_string(),
                display_name: Some("LAPTOP".into()),
                own: true,
                administrator: true,
            },
            node::Device {
                id: peer_id.clone(),
                display_name: Some("u22sz".into()),
                own: false,
                administrator: false,
            },
        ],
        administrator: true,
        files: shares::Snapshot::for_test(
            true,
            vec![peer_id.clone()],
            Vec::new(),
            vec![old_paused.clone()],
            BTreeMap::new(),
        ),
        ..Default::default()
    };

    static RECENCY_WORKER: OnceLock<Worker> = OnceLock::new();
    let ui = Ui::new(
        RECENCY_WORKER.get_or_init(|| Worker {
            sender: tokio::sync::mpsc::unbounded_channel().0,
            state: Arc::new(Mutex::new(Snapshot::default())),
            #[cfg(all(windows, feature = "host-runtime"))]
            active_client: Default::default(),
        }),
        with_local_member(initial),
    );
    ui.developer_debug.set(true);
    ui.navigate(Route::Files(None));

    let step = signal(0u32);
    element::set_interval(Duration::from_secs(1), move || {
        let next_step = step.get() + 1;
        step.set(next_step);
        ui.state.update(|snapshot| {
            let invalid_share = FileShareStatus {
                id: 10,
                peer: peer_id.clone(),
                items: vec![FileShareItem {
                    entry_id: 1,
                    task_id: "share-invalid".into(),
                    name: "missing.bin".into(),
                    size: 0,
                    directory: false,
                    outcome: FileShareItemOutcome::InvalidSource {
                        detail: "unreadable source".into(),
                    },
                }],
            };
            let failed_share = FileShareStatus {
                id: 11,
                peer: peer_id.clone(),
                items: vec![FileShareItem {
                    entry_id: 1,
                    task_id: "share-restart".into(),
                    name: "retry.bin".into(),
                    size: 4096,
                    directory: false,
                    outcome: FileShareItemOutcome::Task {
                        status: Box::new(make_file_task(
                            "share-restart",
                            "send",
                            &peer_id,
                            "retry.bin",
                            false,
                            FileState::Paused,
                            1024,
                            4096,
                            None,
                            Some(FileError::RestartRequired),
                        )),
                    },
                }],
            };
            let (shares, tasks) = match next_step {
                1 => (vec![invalid_share], vec![old_paused.clone()]),
                2 => (vec![invalid_share, failed_share], vec![old_paused.clone()]),
                3 => {
                    let mut updated_task = old_paused.clone();
                    updated_task.error = Some(FileError::AccessRevoked);
                    (vec![invalid_share, failed_share], vec![updated_task])
                }
                _ => return,
            };
            let mut next_files = shares::Snapshot::for_test(
                true,
                vec![peer_id.clone()],
                shares,
                tasks,
                BTreeMap::new(),
            );
            next_files.sync_error_from(&snapshot.files);
            snapshot.files = next_files;
        });
    });

    ui.screen_region()
}

#[cfg(feature = "host-runtime")]
#[test]
fn newer_share_failures_are_not_shadowed_by_older_paused_task_errors_in_ui() {
    let clock = Clock::manual(SystemTime::UNIX_EPOCH);
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(720.0)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<FilesErrorRecencyDuringRefresh>());
    let initial = core.commit().expect("initial error recency mounted");

    let has_diag_issue_detail = |items: &[MountItem], expected: &str| {
        let parents = mount_parents(items);
        let title_parents: Vec<u32> = items
            .iter()
            .filter_map(|item| match item {
                MountItem::Text { id, text, .. }
                    if matches!(text.text.as_str(), "接收文件" | "节点或服务报告最近错误") =>
                {
                    parents.get(id).copied()
                }
                _ => None,
            })
            .collect();
        items.iter().any(|item| {
            matches!(
                item,
                MountItem::Text { id, text, .. }
                    if text.text == expected
                        && parents.get(id).is_some_and(|parent| title_parents.contains(parent))
            )
        })
    };

    assert!(initial.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "最近文件错误：暂时联系不到接收设备。")
    }));
    let diag = press(&mut core, find_press_node(&initial.items, "打开自诊断"));
    assert!(has_diag_issue_detail(&diag, "暂时联系不到接收设备。"));

    // Tick 1: new grouped share InvalidSource overrides older paused task error in both surfaces.
    core.run_component_tasks();
    clock.advance_to(clock.now() + Duration::from_secs(1));
    core.run_component_tasks();
    let tick1 = core.commit().expect("tick 1 applied");
    assert!(tick1.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "最近文件错误：源文件不可读 · unreadable source")
    }));
    assert!(
        tick1.items.iter().any(|item| {
            matches!(item, MountItem::Text { text, .. } if text.text == "源文件不可读 · unreadable source")
        }),
        "self-diagnostics issue detail must update to InvalidSource"
    );

    // Tick 2: newer grouped share RestartRequired overrides both older task and earlier share errors.
    clock.advance_to(clock.now() + Duration::from_secs(1));
    core.run_component_tasks();
    let tick2 = core.commit().expect("tick 2 applied");
    assert!(tick2.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "最近文件错误：接收端已清理半文件。请从头发送。")
    }));
    assert!(
        tick2.items.iter().any(|item| {
            matches!(item, MountItem::Text { text, .. } if text.text == "接收端已清理半文件。请从头发送。")
        }),
        "self-diagnostics issue detail must update to RestartRequired"
    );

    // Tick 3: older task changes to a newer error (AccessRevoked) and now takes precedence.
    clock.advance_to(clock.now() + Duration::from_secs(1));
    core.run_component_tasks();
    let tick3 = core.commit().expect("tick 3 applied");
    assert!(tick3.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "最近文件错误：文件访问权限已撤销")
    }));
    assert!(
        tick3.items.iter().any(|item| {
            matches!(item, MountItem::Text { text, .. } if text.text == "文件访问权限已撤销")
        }),
        "self-diagnostics issue detail must update to AccessRevoked"
    );
}

static CLIPBOARD_WORKER: OnceLock<Worker> = OnceLock::new();
static CLIPBOARD_ACTIONS: Mutex<
    Option<tokio::sync::mpsc::UnboundedReceiver<crate::node::Submission>>,
> = Mutex::new(None);

#[test]
fn repeated_clipboard_failure_becomes_latest_only_when_the_count_changes() {
    let clipboard_error = "剪贴板传输中断或超时";
    let file_error = "文件访问权限已撤销";
    let panel = |failed| {
        clipboard::Panel::from_test_status(ClipboardStatus {
            capability: clipboard_capability(),
            enabled: true,
            current_formats: vec![],
            announced: 0,
            received: 0,
            installed: 0,
            served: 0,
            body_bytes: 0,
            rendered: 0,
            failed,
            paste_rate_bytes_per_sec: 0,
            paste_active: false,
            last_error: Some(clipboard_error.into()),
        })
    };
    let mut snapshot = Snapshot {
        clipboard: Some(panel(1)),
        ..Default::default()
    };
    let latest = |snapshot: &Snapshot| diagnostics::Summary::from_snapshot(snapshot).last_error;
    assert_eq!(latest(&snapshot).as_deref(), Some(clipboard_error));

    snapshot.files = shares::Snapshot::for_test(
        true,
        vec!["peer".into()],
        vec![],
        vec![make_file_task(
            "revoked",
            "send",
            "peer",
            "file.txt",
            false,
            FileState::Paused,
            0,
            1,
            None,
            Some(FileError::AccessRevoked),
        )],
        BTreeMap::new(),
    );
    assert_eq!(latest(&snapshot).as_deref(), Some(file_error));

    let mut unchanged = panel(1);
    unchanged.sync_error_from(snapshot.clipboard.as_ref());
    snapshot.clipboard = Some(unchanged);
    assert_eq!(latest(&snapshot).as_deref(), Some(file_error));

    let mut repeated = panel(2);
    repeated.sync_error_from(snapshot.clipboard.as_ref());
    snapshot.clipboard = Some(repeated);
    assert_eq!(latest(&snapshot).as_deref(), Some(clipboard_error));
}

#[component]
fn ClipboardDuringRefresh() -> impl IntoElement {
    let peer_id = "2222222222222222222222222222222222222222222222222222222222222222".to_string();
    let initial = Snapshot {
        stage: Stage::Ready,
        devices: vec![
            node::Device {
                id: "1111111111111111111111111111111111111111111111111111111111111111".into(),
                display_name: Some("win11".into()),
                own: true,
                administrator: true,
            },
            node::Device {
                id: peer_id.clone(),
                display_name: Some("u22sz".into()),
                own: false,
                administrator: false,
            },
        ],
        administrator: true,
        clipboard: Some(clipboard::Panel::from_test_status_with_peers(
            ClipboardStatus {
                capability: clipboard_capability(),
                enabled: true,
                announced: 1,
                received: 1,
                installed: 1,
                served: 0,
                body_bytes: 0,
                rendered: 0,
                failed: 0,
                paste_rate_bytes_per_sec: 0,
                paste_active: false,
                current_formats: vec![Format::PlainUtf8],
                last_error: None,
            },
            vec![(peer_id.clone(), true)],
        )),
        ..Default::default()
    };
    let worker = CLIPBOARD_WORKER.get_or_init(|| {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        *CLIPBOARD_ACTIONS.lock().expect("clipboard action receiver") = Some(receiver);
        Worker {
            sender,
            state: Arc::new(Mutex::new(Snapshot::default())),
            #[cfg(all(windows, feature = "host-runtime"))]
            active_client: Default::default(),
        }
    });
    let ui = Ui::new(worker, with_local_member(initial));
    ui.cross_tab.set(cross_v3::CrossTab::Clipboard);
    ui.developer_debug.set(true);
    ui.navigate(Route::Cross);

    let tick = std::cell::Cell::new(0u8);
    let peer_for_tick = peer_id;
    set_interval(Duration::from_secs(1), move || {
        let next_tick = tick.get().saturating_add(1);
        tick.set(next_tick);
        ui.state.update(|snapshot| {
            let previous = snapshot.clipboard.as_ref();
            let mut next = match next_tick {
                1 => clipboard::Panel::from_test_status_with_peers(
                    ClipboardStatus {
                        capability: clipboard_capability(),
                        enabled: true,
                        announced: 2,
                        received: 2,
                        installed: 2,
                        served: 1,
                        body_bytes: 2048,
                        rendered: 1,
                        failed: 1,
                        paste_rate_bytes_per_sec: 12_500_000,
                        paste_active: true,
                        current_formats: vec![
                            Format::HtmlFragment,
                            Format::PlainUtf8,
                            Format::FileSelection,
                        ],
                        last_error: Some(
                            "clipboard fetch failed token=TOPSECRET miocube://invite/LEAK".into(),
                        ),
                    },
                    vec![(peer_for_tick.clone(), true)],
                ),
                _ => clipboard::Panel::from_test_status_with_peers(
                    ClipboardStatus {
                        capability: clipboard_capability(),
                        enabled: false,
                        announced: 2,
                        received: 2,
                        installed: 2,
                        served: 1,
                        body_bytes: 2048,
                        rendered: 1,
                        failed: 1,
                        paste_rate_bytes_per_sec: 0,
                        paste_active: false,
                        current_formats: vec![Format::FileSelection],
                        last_error: None,
                    },
                    vec![(peer_for_tick.clone(), false)],
                ),
            };
            next.sync_error_from(previous);
            snapshot.clipboard = Some(next);
        });
    });

    ui.screen_region()
}

#[test]
fn clipboard_panel_refreshes_counters_formats_and_errors_without_destroying_controls() {
    let clock = Clock::manual(SystemTime::UNIX_EPOCH);
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(720.0)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<ClipboardDuringRefresh>());
    let initial = core.commit().expect("clipboard screen mounted");

    let toggle_btn = find_press_node(&initial.items, "关闭剪贴板接力");
    let peer_btn = find_press_node(&initial.items, "禁止 u22sz");
    let diag_btn = find_press_node(&initial.items, "打开自诊断");
    let clipboard_tab = find_press_node(&initial.items, "剪贴板");
    let preserved = [toggle_btn, peer_btn, diag_btn, clipboard_tab];

    assert!(initial.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "当前格式：纯文本")
    }));
    assert!(initial.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "公告 1 · 接收 1 · 安装 1 · 供数 0 · 正文 0 B · 呈现 0 · 失败 0")
    }));

    // Click peer access toggle before refresh: emits ClipboardAccess(..., false).
    assert!(core.component_event(peer_btn, EventKind::Press, &EventPayload::None));
    {
        let mut rx_guard = CLIPBOARD_ACTIONS.lock().expect("clipboard action receiver");
        let rx = rx_guard.as_mut().expect("receiver present");
        let action = rx
            .try_recv()
            .expect("ClipboardAccess action emitted")
            .action;
        assert!(matches!(action, Action::ClipboardAccess(_, false)));
    }

    // Tick 1: updated formats, all 7 counters, and redacted last_error appear without deleting controls.
    core.run_component_tasks();
    clock.advance_to(clock.now() + Duration::from_secs(1));
    core.run_component_tasks();
    let tick1 = core.commit().expect("tick 1 applied");
    assert!(
        !tick1
            .items
            .iter()
            .any(|item| matches!(item, MountItem::Delete { id } if preserved.contains(id))),
        "clipboard counter/error refresh deleted unchanged controls"
    );
    assert!(tick1.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "当前格式：HTML 片段 · 纯文本 · 文件选区")
    }));
    let counter_id = tick1
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Text { id, text, .. }
                if text.text
                    == "公告 2 · 接收 2 · 安装 2 · 供数 1 · 正文 2.0 KiB · 呈现 1 · 失败 1" =>
            {
                Some(*id)
            }
            _ => None,
        })
        .expect("cumulative clipboard counters");
    let panel_error = tick1
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Text { text, .. } if text.text.starts_with("最近错误：") => {
                Some(text.text.as_str())
            }
            _ => None,
        })
        .expect("clipboard panel error text");
    for text in [panel_error] {
        assert!(text.contains("clipboard fetch failed"));
        assert!(!text.contains("TOPSECRET"));
        assert!(!text.contains("LEAK"));
        assert!(text.contains("token=[已隐藏]"));
        assert!(text.contains("[已隐藏链接]"));
    }

    let diag = press(&mut core, diag_btn);
    {
        let mut rx_guard = CLIPBOARD_ACTIONS.lock().expect("clipboard action receiver");
        let rx = rx_guard.as_mut().expect("receiver present");
        let action = rx.try_recv().expect("RunNetcheck action emitted").action;
        assert!(matches!(action, Action::RunNetcheck));
    }
    let diag_details = press(&mut core, find_press_node(&diag, "技术参数"));
    let diag_error = diag_details
        .iter()
        .find_map(|item| match item {
            MountItem::Text { text, .. } if text.text.contains("clipboard fetch failed") => {
                Some(text.text.as_str())
            }
            _ => None,
        })
        .expect("self-diagnostics clipboard error text in L2 technical drawer");
    assert!(!diag_error.contains("TOPSECRET"));
    assert!(!diag_error.contains("LEAK"));
    assert!(diag_error.contains("token=[已隐藏]"));
    assert!(diag_error.contains("[已隐藏链接]"));
    assert!(diag_details.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text.contains("剪贴板 开(公2/收2/装2/供1/呈1/败1) · 格式：HTML 片段 · 纯文本 · 文件选区"))
    }));

    // Tick 2: disabling relay hides stale formats, not the cumulative counters.
    // The peer permission and its existing control can still be updated.
    clock.advance_to(clock.now() + Duration::from_secs(1));
    core.run_component_tasks();
    let tick2 = core.commit().expect("tick 2 applied");
    assert!(
        !tick2
            .items
            .iter()
            .any(|item| matches!(item, MountItem::Delete { id } if preserved.contains(id))),
        "peer toggle refresh deleted unchanged controls"
    );
    assert!(tick2.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "当前格式：无")
    }));
    assert!(tick2.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text.contains("剪贴板 关(公2/收2/装2/供1/呈1/败1) · 格式：无"))
    }));
    assert!(
        !tick2.items.iter().any(|item| match item {
            MountItem::Delete { id } => *id == counter_id,
            MountItem::Text { id, text, .. } =>
                *id == counter_id
                    && text.text
                        != "公告 2 · 接收 2 · 安装 2 · 供数 1 · 正文 2.0 KiB · 呈现 1 · 失败 1",
            _ => false,
        })
    );
    assert!(tick2.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "允许 u22sz")
    }));
    assert!(core.component_event(peer_btn, EventKind::Press, &EventPayload::None));
    {
        let mut rx_guard = CLIPBOARD_ACTIONS.lock().expect("clipboard action receiver");
        let rx = rx_guard.as_mut().expect("receiver present");
        let action = rx
            .try_recv()
            .expect("second ClipboardAccess action emitted")
            .action;
        assert!(matches!(action, Action::ClipboardAccess(_, true)));
    }
}

#[test]
fn clipboard_paste_rate_displays_in_diagnostics_and_resets_when_idle() {
    let active = clipboard::Panel::from_test_status(ClipboardStatus {
        capability: clipboard_capability(),
        enabled: true,
        current_formats: vec![Format::FileSelection],
        announced: 1,
        received: 1,
        installed: 1,
        served: 0,
        body_bytes: 4 * 1024 * 1024,
        rendered: 0,
        failed: 0,
        paste_rate_bytes_per_sec: 25_600_000,
        paste_active: true,
        last_error: None,
    });
    assert!(
        active.diagnostic().slot.status.contains("粘贴 25.60 MB/s"),
        "unexpected active diagnostic: {}",
        active.diagnostic().slot.status
    );

    let idle = clipboard::Panel::from_test_status(ClipboardStatus {
        capability: clipboard_capability(),
        enabled: true,
        current_formats: vec![Format::FileSelection],
        announced: 1,
        received: 1,
        installed: 1,
        served: 0,
        body_bytes: 4 * 1024 * 1024,
        rendered: 1,
        failed: 0,
        paste_rate_bytes_per_sec: 0,
        paste_active: false,
        last_error: None,
    });
    assert!(
        !idle.diagnostic().slot.status.contains("粘贴"),
        "idle diagnostic should omit paste rate: {}",
        idle.diagnostic().slot.status
    );
    assert_eq!(clipboard::format_paste_rate(0), "0 B/s");
    assert_eq!(clipboard::format_paste_rate(850_000), "850.0 KB/s");
    assert_eq!(clipboard::format_paste_rate(12_500_000), "12.50 MB/s");
}

static INPUT_ACTIONS: Mutex<Option<UnboundedReceiver<crate::node::Submission>>> = Mutex::new(None);
static LAYOUT_ACTIONS: Mutex<Option<UnboundedReceiver<crate::node::Submission>>> = Mutex::new(None);

#[derive(Clone, PartialEq, Props)]
struct DesktopInputFixture {
    #[prop(default)]
    layout_drag: bool,
}

#[component]
fn DesktopInputDuringRefresh(props: DesktopInputFixture) -> impl IntoElement {
    use input_values::{
        Arrangement, DesktopDragStatus, DesktopInputEndReason, DesktopInputStatus, Placement,
        Point, Rect,
    };

    let ids = [
        "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
        "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c",
        "fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025",
    ];
    let [here, left, right] = ids.map(|id| id.parse().unwrap());
    let monitors = vec![Rect::new(0, 0, 1600, 900)];
    let local_monitors = if props.layout_drag {
        vec![Rect::new(0, 0, 3840, 2160), Rect::new(3840, 0, 6400, 1440)]
    } else {
        monitors.clone()
    };
    let right_x = Rect::bounds(&local_monitors).unwrap().right;
    let arrangement = Arrangement::new(
        [(here, 0), (left, -1600), (right, right_x)]
            .into_iter()
            .map(|(node, x)| Placement {
                node,
                offset: Point::new(x, 0),
                monitors: if node == here {
                    local_monitors.clone()
                } else {
                    monitors.clone()
                },
            })
            .collect(),
    )
    .unwrap();
    let input = DesktopInputStatus {
        capable: true,
        enabled: true,
        available: true,
        standby: [left, right].into(),
        arrangement: Some(arrangement),
        layout_version: Some((1, here)),
        layout_pending_peers: Some(2),
        display_sizes: [(here, local_monitors)].into(),
        ..Default::default()
    };
    let initial = Snapshot {
        stage: Stage::Ready,
        devices: ids
            .into_iter()
            .zip(["本机", "左方设备", "右方设备"])
            .enumerate()
            .map(|(index, (id, name))| node::Device {
                id: id.into(),
                display_name: Some(name.into()),
                own: index == 0,
                administrator: false,
            })
            .collect(),
        desktop_input: desktop_input::ViewState::with_status(input.clone()),
        ..Default::default()
    };
    static WORKER: OnceLock<Worker> = OnceLock::new();
    static LAYOUT_WORKER: OnceLock<Worker> = OnceLock::new();
    let (worker, actions) = if props.layout_drag {
        (&LAYOUT_WORKER, &LAYOUT_ACTIONS)
    } else {
        (&WORKER, &INPUT_ACTIONS)
    };
    let ui = Ui::new(
        worker.get_or_init(|| {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            *actions.lock().unwrap() = Some(receiver);
            Worker {
                sender,
                state: Arc::new(Mutex::new(Snapshot::default())),
                #[cfg(all(windows, feature = "host-runtime"))]
                active_client: Default::default(),
            }
        }),
        initial,
    );
    ui.developer_debug.set(true);
    ui.navigate(Route::Cross);

    let tick = std::cell::Cell::new(0u32);
    element::set_interval(Duration::from_secs(2), move || {
        tick.set(tick.get() + 1);
        let mut next = input.clone();
        match tick.get() {
            1 => {
                next.controlling = Some(right);
                next.drag = DesktopDragStatus::Hovering;
            }
            2 | 3 => {
                // The stream viewer suspends only the left-hand peer.
                next.standby.remove(&left);
                next.suspended_for_stream.insert(left);
                if tick.get() == 2 {
                    next.controlled_by = Some(right);
                    next.last_reason = Some(DesktopInputEndReason::AckTimeout);
                    next.drop_error =
                        Some(r"failed C:\private\desktop.txt token=SECRET_DROP".into());
                    next.drag = DesktopDragStatus::Transferring(1);
                }
            }
            _ => {}
        }
        next.display_sizes
            .insert(right, vec![Rect::new(0, 0, 1920, 1080)]);
        next.permitted_members.insert(right);
        ui.state.update(|snapshot| {
            snapshot.desktop_input = desktop_input::ViewState::with_status(next);
            snapshot.devices[2].display_name = Some("右方设备（已更新）".into());
        });
    });
    ui.screen_region()
}

#[test]
fn desktop_input_refresh_keeps_selection_offset_and_force_reclaim_live_across_tabs() {
    let clock = Clock::manual(SystemTime::UNIX_EPOCH);
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(760.0)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::new::<DesktopInputDuringRefresh>(|| {
        DesktopInputFixture { layout_drag: false }
    }));
    let initial = core.commit().expect("DesktopInput mounted");
    let [peer, right, force, edit, clipboard, diag_btn, desktop_input] = [
        "右方设备",
        "右侧",
        "一键强制释放／归还键鼠",
        "编辑屏幕摆放",
        "剪贴板",
        "打开自诊断",
        "键鼠共享",
    ]
    .map(|label| find_press_node(&initial.items, label));
    let offset = initial
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Input { id, .. } => Some(*id),
            _ => None,
        })
        .expect("offset input");
    assert!(core.component_event(peer, EventKind::Press, &EventPayload::None));
    assert!(core.component_event(
        offset,
        EventKind::ChangeText,
        &EventPayload::Text {
            text: "37".into(),
            count: 1,
        }
    ));
    core.commit();
    core.run_component_tasks();
    for expected in [
        "正在控制对端 · 右方设备（已更新）",
        "正被对端控制 · 右方设备（已更新）",
    ] {
        clock.advance_to(clock.now() + Duration::from_secs(2));
        core.run_component_tasks();
        let refresh = core.commit().expect("status refresh");
        assert!(
            refresh.items.iter().any(|item| {
                matches!(item, MountItem::Text { text, .. } if text.text == expected)
            })
        );
        if expected.starts_with("正被") {
            assert!(refresh.items.iter().any(|item| matches!(
                item, MountItem::Text { text, .. } if text.text == "左方设备 · 已因桌面串流暂停"
            )));
        }
        assert!(!refresh.items.iter().any(|item| {
            matches!(item, MountItem::Delete { id } | MountItem::Remove { id }
                if [peer, right, force, edit, offset, diag_btn].contains(id))
        }));
    }
    assert!(core.component_event(right, EventKind::Press, &EventPayload::None));
    assert!(core.component_event(force, EventKind::Press, &EventPayload::None));
    {
        let mut receiver = INPUT_ACTIONS.lock().unwrap();
        let receiver = receiver.as_mut().unwrap();
        assert!(
            matches!(
                receiver.try_recv().unwrap().action,
                Action::DesktopInput(desktop_input::Action::Refresh(_))
            ),
            "opening the cross-screen workbench refreshes the initial peer"
        );
        let Action::DesktopInput(desktop_input::Action::Refresh(selected)) =
            receiver.try_recv().unwrap().action
        else {
            panic!("selecting a peer should refresh its display");
        };
        assert!(matches!(receiver.try_recv().unwrap().action,
            Action::DesktopInput(desktop_input::Action::Arrange { peer, edge: input_values::Edge::Right, offset: 37 }) if peer == selected));
        assert!(matches!(
            receiver.try_recv().unwrap().action,
            Action::DesktopInput(desktop_input::Action::ForceRelease)
        ));
    }

    assert!(core.component_event(clipboard, EventKind::Press, &EventPayload::None));
    core.commit();
    let diag = press(&mut core, diag_btn);
    let details = press(&mut core, find_press_node(&diag, "技术参数"));
    assert!(details.iter().any(|item| matches!(
        item, MountItem::Text { text, .. } if text.text.contains("1 台对端 · 已因桌面串流暂停")
    )));
    let copy = find_press_node(&details, "复制脱敏摘要");
    assert!(core.component_event(copy, EventKind::Press, &EventPayload::None));
    let copied = core
        .commit()
        .expect("DesktopInput copied from Clipboard tab");
    let summary = copied
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Command { command, .. } => {
                let text = format!("{command:?}");
                text.contains("MioCube 诊断摘要").then_some(text)
            }
            _ => None,
        })
        .expect("copied diagnostic summary");
    for expected in [
        "正被对端控制",
        "1 台对端 · 已因桌面串流暂停",
        "正在投放 1 组文件",
        "输入确认超时",
        "文件投放失败",
    ] {
        assert!(summary.contains(expected), "{summary}");
    }
    for forbidden in [
        "desktop.txt",
        "SECRET_DROP",
        "private",
        "左方设备",
        "3d4017c3e843",
    ] {
        assert!(!summary.contains(forbidden), "{summary}");
    }
    press(&mut core, find_accessible_view(&diag, "关闭"));

    assert!(core.component_event(desktop_input, EventKind::Press, &EventPayload::None));
    let active = core
        .commit()
        .expect("DesktopInput reopened while streaming");
    let suspension = active
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Text { id, text, .. } if text.text == "左方设备 · 已因桌面串流暂停" => {
                Some(*id)
            }
            _ => None,
        })
        .expect("only the left-hand peer is suspended");
    for ready in [1, 2] {
        clock.advance_to(clock.now() + Duration::from_secs(2));
        core.run_component_tasks();
        let refresh = core.commit().expect("DesktopInput standby refreshed");
        let label = format!("待命 · {ready} 台对端就绪");
        assert!(refresh.items.iter().any(|item| matches!(
            item, MountItem::Text { text, .. } if text.text == label
        )));
        let suspension_removed = refresh.items.iter().any(|item| {
            matches!(
                item, MountItem::Remove { id } | MountItem::Delete { id } if *id == suspension
            )
        });
        assert_eq!(suspension_removed, ready == 2);
    }
}

#[test]
fn desktop_input_layout_drag_releases_and_saves_the_moved_tile() {
    use nsh_core::{PointerType, ROOT_ID, TouchEvent, TouchPhase, TouchPoint};

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(950.0)));
    core.mount_root(&element::Root::new::<DesktopInputDuringRefresh>(|| {
        DesktopInputFixture { layout_drag: true }
    }));
    let initial = core.commit().expect("DesktopInput mounted");
    assert!(initial.items.iter().any(|item| matches!(
        item, MountItem::Text { text, .. } if text.text == "布局 v1 · 2 台待同步"
    )));
    let edit = find_press_node(&initial.items, "编辑屏幕摆放");
    assert!(core.component_event(edit, EventKind::Press, &EventPayload::None));
    let editor = core.commit().expect("layout editor mounted");
    let remote = editor
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Text { id, text, .. } if text.text == "右方设备" => Some(*id),
            _ => None,
        })
        .expect("right-hand tile label");
    let tile = editor
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Insert { parent, child, .. } if *child == remote => Some(*parent),
            _ => None,
        })
        .expect("right-hand tile");
    assert!(editor.items.iter().any(|item| matches!(
        item, MountItem::Events { id, events } if *id == tile && events.contains(EventKind::Touch)
    )));

    for (phase, dx, dy, timestamp) in [
        (TouchPhase::Start, 0.0, 0.0, 0.0),
        (TouchPhase::Move, 4.0, 0.0, 0.016),
        (TouchPhase::Move, 40.0, 12.0, 0.032),
        (TouchPhase::End, 60.0, 24.0, 0.048),
    ] {
        let payload = EventPayload::Touch(Box::new(TouchEvent {
            phase,
            timestamp,
            modifiers: Default::default(),
            activated: None,
            points: vec![TouchPoint {
                id: 1,
                target: tile,
                path: if phase == TouchPhase::Start {
                    vec![tile]
                } else {
                    Vec::new()
                },
                page: point(px(500.0 + dx), px(350.0 + dy)),
                location: point(px(20.0 + dx), px(20.0 + dy)),
                changed: true,
                pointer_type: PointerType::Mouse,
                pressure: TouchPoint::default_pressure(phase, true),
                tilt_x: 0.0,
                tilt_y: 0.0,
                coalesced: Vec::new(),
                eraser: false,
                barrel: false,
            }],
        }));
        core.component_event(ROOT_ID, EventKind::Touch, &payload);
    }
    core.run_component_tasks();
    let released = core.commit().expect("release updated the layout");
    let save = find_all_press_nodes(&released.items, "保存布局")
        .into_iter()
        .next()
        .unwrap_or_else(|| find_press_node(&editor.items, "保存布局"));
    assert!(core.component_event(save, EventKind::Press, &EventPayload::None));
    let mut actions = LAYOUT_ACTIONS.lock().unwrap();
    assert!(matches!(
        actions.as_mut().unwrap().try_recv().unwrap().action,
        Action::DesktopInput(desktop_input::Action::Refresh(_))
    ));
    let Action::DesktopInput(desktop_input::Action::Save {
        placements,
        version,
        ..
    }) = actions
        .as_mut()
        .unwrap()
        .try_recv()
        .expect("save after dragging")
        .action
    else {
        panic!("layout was not submitted");
    };
    let [here, left, right] = placements
        .iter()
        .fold([None; 3], |mut devices, p| {
            let index = match p.node.to_string().as_str() {
                "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a" => 0,
                "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c" => 1,
                _ => 2,
            };
            devices[index] = Some(p);
            devices
        })
        .map(Option::unwrap);
    assert_eq!(version, Some((1, here.node)));
    assert_eq!(here.monitors.len(), 2);
    assert_eq!((here.offset.x, here.offset.y), (0, 0));
    assert_eq!((left.offset.x, left.offset.y), (-1600, 0));
    assert!(right.offset.x > 6400 && right.offset.y > 0, "{right:?}");
}

#[test]
fn sanitize_diagnostic_text_redacts_spaced_windows_and_unc_paths() {
    let raw = concat!(
        "open failed at C:\\Users\\Alice Smith\\Documents\\secret report.txt: access denied\n",
        "binary \"C:\\Program Files\\MioCube\\MioCube Onboarding.exe\" exited\n",
        "share \\\\fileserver\\My Shared Folder\\plan v2.docx failed\n",
        "bracketed C:\\work\\Project[Private]\\report.txt and (C:\\work\\dir (2026)\\final[v2].txt), ok\n",
        "  12: miocube::main at C:\\Users\\Bob Jones\\src\\main.rs:42:10\n",
    );
    let sanitized = crate::diagnostics::sanitize_diagnostic_text(raw);
    for forbidden in [
        "Alice",
        "Smith",
        "secret",
        "report.txt",
        "Program Files",
        "MioCube Onboarding.exe",
        "fileserver",
        "Shared Folder",
        "plan v2.docx",
        "Project",
        "Private",
        "final[v2]",
        "2026",
        "Bob",
        "Jones",
    ] {
        assert!(
            !sanitized.contains(forbidden),
            "sanitized output leaked {forbidden:?}: {sanitized}"
        );
    }
    assert!(sanitized.contains("[本地路径]"), "{sanitized}");
    assert!(sanitized.contains("([本地路径]), ok"), "{sanitized}");
    assert!(sanitized.contains("access denied"), "{sanitized}");
}

#[cfg(feature = "host-runtime")]
#[test]
fn links_snapshot_ignores_stale_member_links_seq_while_preserving_ping_round() {
    let network = links::tests::test_network(7);
    let peer = links::tests::test_peer(8);
    let make_links = |path_id: &str, kind: MemberPathKind| MemberLinks {
        network,
        peers: vec![MemberLink {
            peer,
            display_name: Some("peer-a".into()),
            session: Some(MemberLinkSession {
                id: Some("sess-1".into()),
                paths: vec![MemberLinkPath {
                    id: path_id.into(),
                    kind,
                    selected: true,
                    address_scope: None,
                    relay_via: None,
                    quality: MemberPathQuality {
                        rtt_us: Some(5_000),
                        lost_packets: Some(0),
                    },
                }],
            }),
        }],
        member_data_relay_enabled: true,
        member_data_relay_available: true,
    };

    let mut snap = links::Snapshot::default();
    let direct = make_links("p-direct", MemberPathKind::Direct);
    let stale_relay = make_links("p-relay-stale", MemberPathKind::Relay);
    let newer_direct = make_links("p-direct-2", MemberPathKind::Direct);

    snap.refresh(10, Some(direct.clone()));
    assert_eq!(
        snap.current_links().unwrap().peers[0]
            .session
            .as_ref()
            .unwrap()
            .paths[0]
            .id,
        "p-direct"
    );

    // Stale refresh (seq 8 < 10) must not overwrite newer snapshot.
    snap.refresh(8, Some(stale_relay.clone()));
    assert_eq!(
        snap.current_links().unwrap().peers[0]
            .session
            .as_ref()
            .unwrap()
            .paths[0]
            .id,
        "p-direct"
    );

    // Ping round carrying stale seq 9 must still record ping result without regressing links.
    snap.set_test_ping_running(peer, 1);
    let ping1 = MemberPing {
        request_id: 1,
        network,
        session_id: Some("sess-1".into()),
        acquisition: None,
        total_time: Duration::from_millis(20),
        response_time: Some(Duration::from_millis(12)),
        failure: None,
    };
    assert!(snap.apply_ping_round(network, peer, 1, ping1, 9, Some(stale_relay)));
    assert_eq!(
        snap.current_links().unwrap().peers[0]
            .session
            .as_ref()
            .unwrap()
            .paths[0]
            .id,
        "p-direct"
    );
    assert_eq!(snap.last_ping_request_id(&peer), Some(1));

    // Newer seq 11 updates both links and ping.
    let ping2 = MemberPing {
        request_id: 2,
        network,
        session_id: Some("sess-1".into()),
        acquisition: None,
        total_time: Duration::from_millis(15),
        response_time: Some(Duration::from_millis(8)),
        failure: None,
    };
    assert!(snap.apply_ping_round(network, peer, 1, ping2, 11, Some(newer_direct)));
    assert_eq!(
        snap.current_links().unwrap().peers[0]
            .session
            .as_ref()
            .unwrap()
            .paths[0]
            .id,
        "p-direct-2"
    );
    assert_eq!(snap.last_ping_request_id(&peer), Some(2));
}

#[test]
fn desktop_input_reconcile_saved_draft_clears_unchanged_and_rebases_edited_draft() {
    use input_values::{Placement, Point, Rect};

    let local = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"
        .parse()
        .unwrap();
    let v1 = (1u64, local);
    let v2 = (2u64, local);
    let v3 = (3u64, local);

    let placement = |x: i32| Placement {
        node: local,
        monitors: vec![Rect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        }],
        offset: Point { x, y: 0 },
    };
    let submitted = desktop_input::LayoutDraft {
        edit_session_id: 1,
        version: Some(v1),
        placements: vec![placement(0)],
    };

    // Unchanged draft in the same edit session is cleared after save commits.
    let mut current = Some(submitted.clone());
    desktop_input::reconcile_saved_draft(&mut current, &submitted, v2);
    assert!(current.is_none());

    // Locally edited draft in the same edit session is kept and rebased to new_ver.
    let mut edited = Some(desktop_input::LayoutDraft {
        edit_session_id: 1,
        version: Some(v1),
        placements: vec![placement(640)],
    });
    desktop_input::reconcile_saved_draft(&mut edited, &submitted, v2);
    let rebased = edited.expect("edited draft preserved");
    assert_eq!(rebased.version, Some(v2));
    assert_eq!(rebased.placements[0].offset.x, 640);

    // Draft already based on another version keeps its own version.
    let mut other = Some(desktop_input::LayoutDraft {
        edit_session_id: 1,
        version: Some(v3),
        placements: vec![placement(1280)],
    });
    desktop_input::reconcile_saved_draft(&mut other, &submitted, v2);
    assert_eq!(other.unwrap().version, Some(v3));

    // A freshly reopened draft (new edit_session_id) while an older save is in
    // flight must neither be cleared nor silently rebased onto new_ver, even if
    // its version and placements match the older submitted draft.
    let mut reopened_same = Some(desktop_input::LayoutDraft {
        edit_session_id: 2,
        version: Some(v1),
        placements: vec![placement(0)],
    });
    desktop_input::reconcile_saved_draft(&mut reopened_same, &submitted, v2);
    let kept_same = reopened_same.expect("reopened draft must not be cleared");
    assert_eq!(kept_same.edit_session_id, 2);
    assert_eq!(kept_same.version, Some(v1));

    let mut reopened_edited = Some(desktop_input::LayoutDraft {
        edit_session_id: 2,
        version: Some(v1),
        placements: vec![placement(320)],
    });
    desktop_input::reconcile_saved_draft(&mut reopened_edited, &submitted, v2);
    let kept_edited = reopened_edited.expect("reopened edited draft preserved");
    assert_eq!(kept_edited.edit_session_id, 2);
    assert_eq!(kept_edited.version, Some(v1));
    assert_eq!(kept_edited.placements[0].offset.x, 320);
}

#[cfg(feature = "host-runtime")]
#[tokio::test]
async fn external_share_timeout_preserves_existing_user_draft() {
    use miocube_native::native_client::NativeClient;
    use node::backend::{FileController, NodeBackend};

    let dir = std::env::temp_dir().join(format!("miocube-ext-share-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let user_file = dir.join("user_draft.txt");
    let external_file = dir.join("explorer_share.txt");
    std::fs::write(&user_file, b"user").unwrap();
    std::fs::write(&external_file, b"explorer").unwrap();

    let client = NativeClient::create_named(dir.join("node"), std::net::Ipv4Addr::LOCALHOST, None)
        .await
        .unwrap();
    let host = NodeBackend::Standalone(&client);
    let (completed, mut scans) = tokio::sync::mpsc::unbounded_channel();
    let mut controller = FileController::new(completed);
    controller
        .perform(&host, shares::Action::Select(vec![user_file]))
        .await
        .unwrap();
    controller
        .finish_scan(scans.recv().await.unwrap())
        .await
        .unwrap();
    let draft = controller.selected().unwrap().clone();
    assert_eq!(draft.names, ["user_draft.txt"]);

    let (done, receiver) = std::sync::mpsc::channel();
    controller
        .select_external(
            Ok(NodeBackend::Standalone(&client)),
            vec![external_file.clone()],
            done,
        )
        .unwrap();
    let expired = scans.recv().await.unwrap();
    drop(receiver);
    assert!(controller.finish_scan(expired).await.is_err());
    assert!(
        controller.selected() == Some(&draft),
        "timed-out external share must not overwrite existing user draft"
    );

    // A successful open may already have posted its completion when Explorer
    // replaces it. Only the latest handoff can publish a draft or report success.
    let (old_done, old_receiver) = std::sync::mpsc::channel();
    controller
        .select_external(
            Ok(NodeBackend::Standalone(&client)),
            vec![dir.join("user_draft.txt")],
            old_done,
        )
        .unwrap();
    let late = scans.recv().await.unwrap();
    let (done, receiver) = std::sync::mpsc::channel();
    controller
        .select_external(Ok(host), vec![external_file], done)
        .unwrap();
    assert!(old_receiver.try_recv().unwrap().is_err());
    assert!(controller.finish_scan(late).await.unwrap().is_none());
    assert!(controller.selected() == Some(&draft));

    controller
        .finish_scan(scans.recv().await.unwrap())
        .await
        .unwrap();
    assert_eq!(receiver.try_recv().unwrap(), Ok(()));
    let selected = controller.selected().unwrap().clone();
    assert_ne!(selected.id, draft.id);
    assert_eq!(selected.names, ["explorer_share.txt"]);
    assert!(controller.finish_scan(late).await.unwrap().is_none());
    assert!(controller.selected() == Some(&selected));

    // Closing a session must release both a finished but undelivered scan
    // and the replacement waiting behind it.
    let (closing, active_receipt) = std::sync::mpsc::channel();
    controller
        .select_external(
            Ok(NodeBackend::Standalone(&client)),
            vec![dir.join("user_draft.txt")],
            closing,
        )
        .unwrap();
    let undelivered = scans.recv().await.unwrap();
    let (queued, queued_receipt) = std::sync::mpsc::channel();
    controller
        .select_external(
            Ok(NodeBackend::Standalone(&client)),
            vec![dir.join("explorer_share.txt")],
            queued,
        )
        .unwrap();
    controller.shutdown().await;
    assert!(active_receipt.try_recv().unwrap().is_err());
    assert!(queued_receipt.try_recv().unwrap().is_err());
    assert!(controller.finish_scan(undelivered).await.unwrap().is_none());
    assert!(controller.selected().is_none());
    client.close().await.unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn launch_profile_keys_isolate_same_basename_distinct_dirs_and_keep_default_unchanged() {
    let default_cfg = crate::launch::LaunchConfig::parse(std::iter::empty::<&str>()).unwrap();
    assert_eq!(default_cfg.profile_name(), None);
    assert_eq!(
        crate::windows_share_ipc::pipe_name("S-1-5-21-100", default_cfg.profile_name()),
        r"\\.\pipe\MioCube.Share.S-1-5-21-100"
    );

    let root =
        std::env::temp_dir().join(format!("miocube-profile-key-test-{}", std::process::id()));
    let dir_a = root.join("alpha").join("work-1");
    let dir_b = root.join("beta").join("work-1");
    let key_a = crate::launch::validate_data_dir(&dir_a).unwrap();
    let key_b = crate::launch::validate_data_dir(&dir_b).unwrap();
    assert_ne!(
        key_a, key_b,
        "same basename in different dirs must not collide"
    );
    assert!(key_a.starts_with("work-1-"), "{key_a}");
    assert!(key_b.starts_with("work-1-"), "{key_b}");
    assert!(
        key_a
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    );
    assert!(
        key_b
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    );
    assert_ne!(
        crate::windows_share_ipc::pipe_name("S-1-5-21-100", Some(&key_a)),
        crate::windows_share_ipc::pipe_name("S-1-5-21-100", Some(&key_b)),
    );

    // Windows case-folding produces identical keys for paths differing only in case.
    let win_upper = miocube_types::profile_key::profile_key_for_path(
        std::path::Path::new(r"C:\Users\Alice\Work-1"),
        "Work-1",
        true,
    );
    let win_lower = miocube_types::profile_key::profile_key_for_path(
        std::path::Path::new(r"c:\users\alice\work-1"),
        "Work-1",
        true,
    );
    assert_eq!(win_upper, win_lower);
    #[cfg(windows)]
    assert_eq!(
        crate::launch::validate_data_dir(std::path::Path::new(r"C:\Users\Alice\Work-1")).unwrap(),
        "Work-1-da51904d4141"
    );
}

#[cfg(feature = "host-runtime")]
#[test]
fn onboarding_stages_distinguish_contacting_awaiting_approval_and_show_full_node_ids() {
    const FULL_LOCAL: &str = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
    const FULL_MEMBER: &str = "fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025";
    const FULL_PENDING: &str = "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c";

    fn build_stage_view(initial: Stage) -> impl IntoElement {
        static WORKER: OnceLock<Worker> = OnceLock::new();
        let snapshot = Snapshot {
            guest_mode: initial == Stage::GuestEnded,
            stage: initial,
            devices: vec![
                node::Device {
                    id: FULL_LOCAL.into(),
                    display_name: Some("Main PC".into()),
                    own: true,
                    administrator: true,
                },
                node::Device {
                    id: FULL_MEMBER.into(),
                    display_name: Some("Other PC".into()),
                    own: false,
                    administrator: false,
                },
            ],
            requests: vec![node::PendingRequest {
                applicant: FULL_PENDING.into(),
                id: "req-1".into(),
                display_name: Some("Guest Laptop".into()),
            }],
            administrator: true,
            holds_genesis: true,
            ..Default::default()
        };
        let ui = Ui::new(
            WORKER.get_or_init(|| Worker {
                sender: tokio::sync::mpsc::unbounded_channel().0,
                state: Arc::new(Mutex::new(Snapshot::default())),
                #[cfg(all(windows, feature = "host-runtime"))]
                active_client: Default::default(),
            }),
            snapshot,
        );
        view().child(ui.screen_region())
    }

    #[component]
    fn ContactingScreen() -> impl IntoElement {
        build_stage_view(Stage::Contacting)
    }

    #[component]
    fn AwaitingApprovalScreen() -> impl IntoElement {
        build_stage_view(Stage::AwaitingApproval)
    }

    #[component]
    fn GuestEndedScreen() -> impl IntoElement {
        build_stage_view(Stage::GuestEnded)
    }

    #[component]
    fn ReadyFullIdsScreen() -> impl IntoElement {
        build_stage_view(Stage::Ready)
    }

    let collect_texts = |items: &[MountItem]| -> Vec<String> {
        items
            .iter()
            .filter_map(|item| match item {
                MountItem::Text { text, .. } => Some(text.text.clone()),
                _ => None,
            })
            .collect()
    };

    let mut contacting = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(480.0)));
    contacting.mount_root(&element::Root::of::<ContactingScreen>());
    let mounted = contacting.commit().expect("contacting mounted");
    let texts = collect_texts(&mounted.items);
    assert!(texts.iter().any(|t| t == "正在联系邀请设备…"), "{texts:?}");

    let mut awaiting = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(480.0)));
    awaiting.mount_root(&element::Root::of::<AwaitingApprovalScreen>());
    let mounted = awaiting.commit().expect("awaiting mounted");
    let texts = collect_texts(&mounted.items);
    assert!(texts.iter().any(|t| t == "等待管理员批准"), "{texts:?}");

    let mut ended = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(480.0)));
    ended.mount_root(&element::Root::of::<GuestEndedScreen>());
    let mounted = ended.commit().expect("guest end page mounted");
    let texts = collect_texts(&mounted.items);
    assert!(texts.iter().any(|t| t == "访客访问已结束"), "{texts:?}");
    assert!(
        !texts.iter().any(|t| t == "本机已离开或被移出网络"),
        "{texts:?}"
    );
    assert!(find_all_press_nodes(&mounted.items, "重新申请加入原网络").is_empty());

    let mut ready = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(480.0)));
    ready.set_content_culling(false);
    ready.mount_root(&element::Root::of::<ReadyFullIdsScreen>());
    let mounted = ready.commit().expect("ready mounted");
    let texts = collect_texts(&mounted.items);
    assert!(
        texts.iter().any(|t| {
            t.strip_prefix("节点 ID：")
                .is_some_and(|id| id.replace(' ', "") == FULL_PENDING)
        }),
        "pending request row must show full node ID: {texts:?}"
    );
    assert!(texts.iter().any(|t| t == "批准加入"), "{texts:?}");
    assert!(texts.iter().any(|t| t == "拒绝"), "{texts:?}");

    #[component]
    fn NetworkFullIdsScreen() -> impl IntoElement {
        let snapshot = Snapshot {
            stage: Stage::Ready,
            devices: vec![
                node::Device {
                    id: FULL_LOCAL.into(),
                    display_name: Some("Local".into()),
                    own: true,
                    administrator: true,
                },
                node::Device {
                    id: FULL_MEMBER.into(),
                    display_name: Some("Member".into()),
                    own: false,
                    administrator: false,
                },
            ],
            requests: vec![node::PendingRequest {
                applicant: FULL_PENDING.into(),
                id: "req-1".into(),
                display_name: Some("Applicant".into()),
            }],
            administrator: true,
            ..Default::default()
        };
        network_v3::network_view(
            signal(snapshot),
            signal(NetworkTab::Members),
            |_| {},
            QR,
            UiPalette::light(),
        )
    }

    let mut members_core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(480.0)));
    members_core.set_content_culling(false);
    members_core.mount_root(&element::Root::of::<NetworkFullIdsScreen>());
    let members = members_core
        .commit()
        .expect("network members and approvals mounted");
    let disclosures = find_all_press_nodes(&members.items, "展开完整节点 ID");
    assert_eq!(disclosures.len(), 3, "local, remote, and pending devices");
    let mut expanded_ids = Vec::new();
    for disclosure in disclosures {
        assert!(members_core.component_event(disclosure, EventKind::Press, &EventPayload::None));
        let expanded = members_core.commit().expect("full node ID revealed");
        expanded_ids.extend(collect_texts(&expanded.items));
    }
    for id in [FULL_LOCAL, FULL_MEMBER, FULL_PENDING] {
        assert!(
            expanded_ids.iter().any(|text| text.replace(' ', "") == id),
            "full ID {id} not displayed"
        );
    }
}

#[cfg(feature = "host-runtime")]
#[test]
fn desktop_stream_host_auto_mute_toggle_defaults_on_and_persists_across_reload() {
    use miocube_native::desktop_stream::ViewerPrefsStore;
    use miocube_types::desktop_stream::{ViewerPrefs, ViewerPrefsPatch};

    let dir =
        std::env::temp_dir().join(format!("miocube-host-mute-ui-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = ViewerPrefsStore::open(dir.clone());
    assert!(store.current().host_mute_enabled);

    static ACTIONS: Mutex<Option<UnboundedReceiver<crate::node::Submission>>> = Mutex::new(None);
    static WORKER: OnceLock<Worker> = OnceLock::new();
    static INITIAL_PREFS: Mutex<Option<ViewerPrefs>> = Mutex::new(None);

    #[component]
    fn HostMutePanel() -> impl IntoElement {
        let mut snapshot = Snapshot {
            stage: Stage::Ready,
            ..Default::default()
        };
        if let Some(prefs) = *INITIAL_PREFS.lock().unwrap() {
            snapshot.desktop_stream.set_test_prefs(prefs);
        }
        let worker = WORKER.get_or_init(|| {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            *ACTIONS.lock().unwrap() = Some(receiver);
            Worker {
                sender,
                state: Arc::new(Mutex::new(Snapshot::default())),
                #[cfg(all(windows, feature = "host-runtime"))]
                active_client: Default::default(),
            }
        });
        let ui = Ui::new(worker, with_local_member(snapshot));
        ui.navigate(Route::Stream);
        ui.screen_region()
    }

    *INITIAL_PREFS.lock().unwrap() = Some(store.current());
    let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(960.0)));
    core.mount_root(&element::Root::of::<HostMutePanel>());
    let mounted = core.commit().expect("host mute panel mounted");
    let toggle = find_press_node(&mounted.items, "被观看时自动静音本机扬声器 · 已开启");
    assert!(core.component_event(toggle, EventKind::Press, &EventPayload::None));
    let toggled = core.commit().expect("host mute toggled");
    assert!(toggled.items.iter().any(|item| {
        matches!(
            item,
            MountItem::Text { text, .. } if text.text == "被观看时自动静音本机扬声器 · 已关闭"
        )
    }));

    let action = ACTIONS
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .try_recv()
        .expect("host mute action emitted")
        .action;
    let patch = match action {
        Action::DesktopStream(desktop_stream::Action::UpdatePrefs(patch)) => patch,
        other => panic!("unexpected action: {:?}", std::mem::discriminant(&other)),
    };
    assert_eq!(patch, ViewerPrefsPatch::HostMuteEnabled(false));
    store.apply_patch(patch).expect("persist host mute toggle");
    drop(store);

    // Reopen prefs store from disk and mount a fresh panel to verify persistence across reload.
    let reloaded = ViewerPrefsStore::open(dir.clone());
    assert!(!reloaded.current().host_mute_enabled);
    *INITIAL_PREFS.lock().unwrap() = Some(reloaded.current());
    let mut core2 = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(960.0)));
    core2.mount_root(&element::Root::of::<HostMutePanel>());
    let remounted = core2.commit().expect("reloaded host mute panel mounted");
    assert!(remounted.items.iter().any(|item| {
        matches!(
            item,
            MountItem::Text { text, .. } if text.text == "被观看时自动静音本机扬声器 · 已关闭"
        )
    }));
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(feature = "host-runtime")]
#[test]
fn desktop_stream_failed_edit_rolls_back_without_losing_pending_audio_and_retry() {
    use miocube_native::desktop_stream::ViewerPrefsStore;
    use miocube_types::desktop_stream::ViewerPrefs;

    let dir = std::env::temp_dir().join(format!(
        "miocube-viewer-audio-ui-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let store = ViewerPrefsStore::open(dir.clone());
    assert!(store.current().audio_enabled);
    assert_eq!(store.current().audio_volume_percent, 100);

    static ACTIONS: Mutex<Option<UnboundedReceiver<crate::node::Submission>>> = Mutex::new(None);
    static WORKER: OnceLock<Worker> = OnceLock::new();
    static INITIAL_PREFS: Mutex<Option<ViewerPrefs>> = Mutex::new(None);

    #[component]
    fn ViewerAudioPanel() -> impl IntoElement {
        let mut snapshot = Snapshot {
            stage: Stage::Ready,
            ..Default::default()
        };
        if let Some(prefs) = *INITIAL_PREFS.lock().unwrap() {
            snapshot.desktop_stream.set_test_prefs(prefs);
        }
        let worker = WORKER.get_or_init(|| {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            *ACTIONS.lock().unwrap() = Some(receiver);
            Worker {
                sender,
                state: Arc::new(Mutex::new(Snapshot::default())),
                #[cfg(all(windows, feature = "host-runtime"))]
                active_client: Default::default(),
            }
        });
        let ui = Ui::new(worker, with_local_member(snapshot));
        ui.navigate(Route::Stream);
        ui.screen_region()
    }

    *INITIAL_PREFS.lock().unwrap() = Some(store.current());
    let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(960.0)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<ViewerAudioPanel>());
    let mounted = core.commit().expect("viewer audio panel mounted");
    let sound_btn = find_press_node(&mounted.items, "声音：开");
    let vol_25 = find_press_node(&mounted.items, "25%");
    let vol_50 = find_press_node(&mounted.items, "50%");
    let vol_75 = find_press_node(&mounted.items, "75%");
    let _vol_100 = find_press_node(&mounted.items, "100% · 已选");
    assert_ne!(vol_25, vol_50);
    assert_ne!(vol_50, vol_75);

    let vsync = find_press_node(&mounted.items, "垂直同步 · 已开启");
    assert!(core.component_event(vsync, EventKind::Press, &EventPayload::None));
    assert!(core.component_event(vol_50, EventKind::Press, &EventPayload::None));
    assert!(core.component_event(sound_btn, EventKind::Press, &EventPayload::None));
    let updated = core.commit().expect("viewer audio updated");
    assert!(updated.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "50% · 已选")
    }));
    assert!(updated.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "声音：关")
    }));

    let mut rx = ACTIONS.lock().unwrap();
    let rx = rx.as_mut().unwrap();
    let mut next = || match rx.try_recv().expect("viewer edit").action {
        Action::DesktopStream(desktop_stream::Action::EditPrefs(edit)) => edit,
        other => panic!("unexpected action: {:?}", std::mem::discriminant(&other)),
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    // A regular file in place of the profile directory prevents publication.
    std::fs::write(&dir, b"blocked").unwrap();
    assert!(runtime.block_on(next().save(&store)).is_err());
    core.run_component_tasks();
    let rolled_back = core.commit().expect("failed edit settled");
    assert!(rolled_back.items.iter().any(|item| matches!(item,
        MountItem::Text { text, .. } if text.text == "垂直同步 · 已开启"
    )));
    assert!(!rolled_back.items.iter().any(|item| matches!(item,
        MountItem::Text { text, .. } if text.text == "100% · 已选" || text.text == "声音：开"
    )));
    std::fs::remove_file(&dir).unwrap();
    assert!(core.component_event(vsync, EventKind::Press, &EventPayload::None));
    let volume = runtime.block_on(next().save(&store)).unwrap();
    assert_eq!(volume.audio_volume_percent, 50);
    assert!(volume.audio_enabled && volume.vsync);
    assert!(!runtime.block_on(next().save(&store)).unwrap().audio_enabled);
    assert!(!runtime.block_on(next().save(&store)).unwrap().vsync);
    core.run_component_tasks();
    let settled = core.commit().expect("retry settled");
    assert!(settled.items.iter().any(|item| matches!(item,
        MountItem::Text { text, .. } if text.text == "垂直同步 · 已关闭"
    )));
    drop(store);

    let reloaded = ViewerPrefsStore::open(dir.clone());
    assert!(!reloaded.current().vsync);
    assert!(!reloaded.current().audio_enabled);
    assert_eq!(reloaded.current().audio_volume_percent, 50);
    *INITIAL_PREFS.lock().unwrap() = Some(reloaded.current());
    let mut core2 = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(960.0)));
    core2.mount_root(&element::Root::of::<ViewerAudioPanel>());
    let remounted = core2.commit().expect("reloaded viewer audio panel mounted");
    assert!(remounted.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "声音：关")
    }));
    assert!(remounted.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "50% · 已选")
    }));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn desktop_stream_audio_degradation_and_host_mute_format_in_panel_and_diagnostics() {
    use miocube_types::desktop_stream::{AudioHostState, Codec, ViewerPhase, ViewerStatus};

    static TEST_SNAPSHOT: Mutex<Option<Snapshot>> = Mutex::new(None);
    static WORKER: OnceLock<Worker> = OnceLock::new();

    #[component]
    fn AudioStatusPanel() -> impl IntoElement {
        let snapshot = TEST_SNAPSHOT.lock().unwrap().clone().unwrap_or_default();
        let worker = WORKER.get_or_init(|| Worker {
            sender: tokio::sync::mpsc::unbounded_channel().0,
            state: Arc::new(Mutex::new(Snapshot::default())),
            #[cfg(all(windows, feature = "host-runtime"))]
            active_client: Default::default(),
        });
        let ui = Ui::new(worker, with_local_member(snapshot));
        ui.developer_debug.set(true);
        ui.navigate(Route::Stream);
        ui.screen_region()
    }

    let collect_texts = |snapshot: Snapshot| -> Vec<String> {
        *TEST_SNAPSHOT.lock().unwrap() = Some(snapshot);
        let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(960.0)));
        core.mount_root(&element::Root::of::<AudioStatusPanel>());
        let mounted = core.commit().expect("audio status panel mounted");
        mounted
            .items
            .iter()
            .filter_map(|item| match item {
                MountItem::Text { text, .. } => Some(text.text.clone()),
                _ => None,
            })
            .collect()
    };

    // Case 1: ProcessLoopback with host speaker muted + active viewer audio metrics.
    let mut live_snap = Snapshot {
        stage: Stage::Ready,
        last_error: diagnostics::record_error(r"audio C:\secret\mute.json token=TOP_SECRET"),
        ..Default::default()
    };
    live_snap
        .desktop_stream
        .set_test_host_audio(Some(AudioHostState::ProcessLoopback), true);
    live_snap.desktop_stream.set_test_playback(ViewerStatus {
        phase: ViewerPhase::Live,
        codec: Some(Codec::H264),
        fps: 60,
        kbps: 8_000,
        decode_present_ms: Some(1),
        audio_state: AudioHostState::ProcessLoopback,
        audio_bitrate_kbps: 128,
        audio_buffer_ms: 40,
        audio_non_silent_frames: 150,
        audio_jitter_ms: 22,
        audio_underruns: 2,
        host_muted: true,
        audio_enabled: true,
        audio_volume_percent: 100,
        ..Default::default()
    });
    let live_texts = collect_texts(live_snap.clone());
    assert!(
        live_texts
            .iter()
            .any(|t| t == "音频：系统采音（已静音本机）"),
        "{live_texts:?}"
    );
    assert!(
        live_texts
            .iter()
            .any(|t| t.contains("音频：系统采音（主机已静音）")
                && t.contains("128 kbps")
                && t.contains("缓冲 40 ms")
                && t.contains("抖动 22 ms")
                && t.contains("欠载 2")
                && t.contains("解码帧 150")),
        "{live_texts:?}"
    );
    let diag_live = diagnostics::Summary::from_snapshot(&live_snap).to_clipboard_text();
    assert!(
        diag_live.contains("音频：系统采音（已静音本机）"),
        "{diag_live}"
    );
    assert!(
        diag_live.contains("音频：系统采音（主机已静音）"),
        "{diag_live}"
    );
    assert!(diag_live.contains("[本地路径]"), "{diag_live}");
    assert!(!diag_live.contains("TOP_SECRET"), "{diag_live}");
    assert!(!diag_live.contains("mute.json"), "{diag_live}");

    // Case 2: EndpointLoopback fallback (older OS / no host mute).
    let mut legacy_snap = Snapshot {
        stage: Stage::Ready,
        ..Default::default()
    };
    legacy_snap
        .desktop_stream
        .set_test_host_audio(Some(AudioHostState::EndpointLoopbackNoMute), false);
    legacy_snap.desktop_stream.set_test_playback(ViewerStatus {
        phase: ViewerPhase::Live,
        audio_state: AudioHostState::EndpointLoopbackNoMute,
        host_muted: false,
        audio_enabled: true,
        ..Default::default()
    });
    let legacy_texts = collect_texts(legacy_snap.clone());
    assert!(
        legacy_texts
            .iter()
            .any(|t| t == "音频：兼容回环（不静音本机）"),
        "{legacy_texts:?}"
    );
    let diag_legacy = diagnostics::Summary::from_snapshot(&legacy_snap).to_clipboard_text();
    assert!(
        diag_legacy.contains("音频：兼容回环（不静音本机）"),
        "{diag_legacy}"
    );

    // Case 3: No output device / audio unavailable (video-only degradation).
    let mut unavail_snap = Snapshot {
        stage: Stage::Ready,
        ..Default::default()
    };
    unavail_snap
        .desktop_stream
        .set_test_host_audio(Some(AudioHostState::Unavailable), false);
    unavail_snap.desktop_stream.set_test_playback(ViewerStatus {
        phase: ViewerPhase::Live,
        audio_state: AudioHostState::Unavailable,
        host_muted: false,
        audio_enabled: true,
        ..Default::default()
    });
    let unavail_texts = collect_texts(unavail_snap.clone());
    assert!(
        unavail_texts
            .iter()
            .any(|t| t == "音频：无输出设备（仅画面）"),
        "{unavail_texts:?}"
    );
    let diag_unavail = diagnostics::Summary::from_snapshot(&unavail_snap).to_clipboard_text();
    assert!(
        diag_unavail.contains("音频：无输出设备（仅画面）"),
        "{diag_unavail}"
    );

    // Case 4: Viewer-local audio playback failure stays distinct from remote host
    // audio state & host mute status while keeping video live.
    let mut local_err_snap = Snapshot {
        stage: Stage::Ready,
        ..Default::default()
    };
    local_err_snap
        .desktop_stream
        .set_test_host_audio(Some(AudioHostState::ProcessLoopback), true);
    local_err_snap
        .desktop_stream
        .set_test_playback(ViewerStatus {
            phase: ViewerPhase::Live,
            audio_state: AudioHostState::ProcessLoopback,
            audio_playback_error: Some("本地音频输出不可用".into()),
            host_muted: true,
            audio_enabled: true,
            ..Default::default()
        });
    let local_err_texts = collect_texts(local_err_snap.clone());
    assert!(
        local_err_texts
            .iter()
            .any(|t| t.contains("音频：本地播放异常（仅画面） · 主机已静音")),
        "{local_err_texts:?}"
    );
    let diag_local_err = diagnostics::Summary::from_snapshot(&local_err_snap).to_clipboard_text();
    assert!(
        diag_local_err.contains("音频：本地播放异常（仅画面） · 主机已静音"),
        "{diag_local_err}"
    );
}

#[test]
fn desktop_stream_ctrl_alt_del_button_only_visible_when_viewing_and_dispatches_action() {
    static TEST_SNAPSHOT: Mutex<Option<Snapshot>> = Mutex::new(None);
    static ACTIONS: Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<crate::node::Submission>>> =
        Mutex::new(None);
    static WORKER: OnceLock<Worker> = OnceLock::new();

    #[component]
    fn CtrlAltDelPanel() -> impl IntoElement {
        let snapshot = TEST_SNAPSHOT.lock().unwrap().clone().unwrap_or_default();
        let worker = WORKER.get_or_init(|| {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            *ACTIONS.lock().unwrap() = Some(receiver);
            Worker {
                sender,
                state: Arc::new(Mutex::new(Snapshot::default())),
                #[cfg(all(windows, feature = "host-runtime"))]
                active_client: Default::default(),
            }
        });
        let ui = Ui::new(worker, with_local_member(snapshot));
        ui.navigate(Route::Stream);
        ui.screen_region()
    }

    // Closed state: button must not be shown.
    *TEST_SNAPSHOT.lock().unwrap() = Some(Snapshot {
        stage: Stage::Ready,
        ..Default::default()
    });
    let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(960.0)));
    core.mount_root(&element::Root::of::<CtrlAltDelPanel>());
    let closed_mounted = core.commit().expect("closed panel mounted");
    assert!(
        find_all_press_nodes(&closed_mounted.items, "发送 Ctrl+Alt+Del").is_empty(),
        "Send Ctrl+Alt+Del button must not be visible while closed"
    );

    // Viewing state: button appears and pressing it emits Action::SendCtrlAltDel.
    let mut open_snap = Snapshot {
        stage: Stage::Ready,
        ..Default::default()
    };
    open_snap
        .desktop_stream
        .set_test_viewing(Some("peer-remote-01".into()));
    *TEST_SNAPSHOT.lock().unwrap() = Some(open_snap);
    let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(960.0)));
    core.mount_root(&element::Root::of::<CtrlAltDelPanel>());
    let open_mounted = core.commit().expect("open panel mounted");
    let target = find_press_node(&open_mounted.items, "发送 Ctrl+Alt+Del");
    assert!(core.component_event(target, EventKind::Press, &EventPayload::None));

    let mut actions = ACTIONS.lock().unwrap();
    let rx = actions.as_mut().expect("action receiver");
    let dispatched = rx.try_recv().expect("SendCtrlAltDel action emitted").action;
    assert!(matches!(
        dispatched,
        Action::DesktopStream(desktop_stream::Action::SendCtrlAltDel)
    ));
}

#[test]
fn desktop_stream_ctrl_alt_del_policy_blocked_renders_guidance_without_disconnecting() {
    use miocube_types::desktop_stream::{
        CtrlAltDelFeedback, CtrlAltDelOutcome, IssueTime, ViewerPhase, ViewerStatus,
    };

    static TEST_SNAPSHOT: Mutex<Option<Snapshot>> = Mutex::new(None);
    static WORKER: OnceLock<Worker> = OnceLock::new();

    #[component]
    fn CtrlAltDelFeedbackPanel() -> impl IntoElement {
        let snapshot = TEST_SNAPSHOT.lock().unwrap().clone().unwrap_or_default();
        let worker = WORKER.get_or_init(|| Worker {
            sender: tokio::sync::mpsc::unbounded_channel().0,
            state: Arc::new(Mutex::new(Snapshot::default())),
            #[cfg(all(windows, feature = "host-runtime"))]
            active_client: Default::default(),
        });
        let ui = Ui::new(worker, with_local_member(snapshot));
        ui.navigate(Route::Stream);
        ui.screen_region()
    }

    let mut snap = Snapshot {
        stage: Stage::Ready,
        ..Default::default()
    };
    snap.desktop_stream
        .set_test_viewing(Some("peer-remote-01".into()));
    snap.desktop_stream.set_test_playback(ViewerStatus {
        phase: ViewerPhase::Live,
        ctrl_alt_del_feedback: Some(CtrlAltDelFeedback {
            outcome: CtrlAltDelOutcome::PolicyBlocked,
            detail: None,
            at: IssueTime::now(),
        }),
        ..Default::default()
    });
    *TEST_SNAPSHOT.lock().unwrap() = Some(snap);

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(960.0)));
    core.mount_root(&element::Root::of::<CtrlAltDelFeedbackPanel>());
    let mounted = core.commit().expect("feedback panel mounted");
    let texts: Vec<String> = mounted
        .items
        .iter()
        .filter_map(|item| match item {
            MountItem::Text { text, .. } => Some(text.text.clone()),
            _ => None,
        })
        .collect();
    assert!(
        texts
            .iter()
            .any(|t| t.contains("SoftwareSASGeneration") && t.contains("Ctrl+Alt+Del")),
        "expected policy guidance text, got {texts:?}"
    );
    assert!(
        texts.iter().any(|t| t.contains("实时观看")),
        "stream should remain Live, got {texts:?}"
    );
    assert!(
        !find_all_press_nodes(&mounted.items, "关闭观看窗口").is_empty(),
        "close viewer button must remain active"
    );
}

#[test]
fn service_mode_vs_standalone_badge_diagnostics_strip_and_log_path() {
    static TEST_SNAPSHOT: Mutex<Option<Snapshot>> = Mutex::new(None);
    static WORKER: OnceLock<Worker> = OnceLock::new();

    #[component]
    fn HeaderAndDiagnosticsPanel() -> impl IntoElement {
        let snapshot = TEST_SNAPSHOT.lock().unwrap().clone().unwrap_or_default();
        let worker = WORKER.get_or_init(|| Worker {
            sender: tokio::sync::mpsc::unbounded_channel().0,
            state: Arc::new(Mutex::new(Snapshot::default())),
            #[cfg(all(windows, feature = "host-runtime"))]
            active_client: Default::default(),
        });
        let ui = Ui::new(worker, with_local_member(snapshot));
        ui.developer_debug.set(true);
        let state = ui.state.get();
        let mode_badge = state.runtime_mode.badge_label().to_owned();
        view()
            .child(view().child(text("MioCube")).child(text(mode_badge)))
            .child(diagnostics::strip(ui))
            .child(diagnostics::diagnostics_panel(ui))
    }

    // 1. Standalone mode renders 独立模式 badge & summary.
    let mut standalone = Snapshot {
        stage: Stage::Ready,
        runtime_mode: node::RuntimeMode::Standalone,
        code: "miocube://invite/SECRET_MUST_NOT_LEAK_STANDALONE".into(),
        ..Default::default()
    };
    standalone.links.set_log_status(
        Some(links::LogAccess::Local(PathBuf::from(
            "/var/local/miocube/link-2026-12-08-standalone.log",
        ))),
        None,
    );
    *TEST_SNAPSHOT.lock().unwrap() = Some(standalone.clone());

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(720.0), Points(960.0)));
    core.mount_root(&element::Root::of::<HeaderAndDiagnosticsPanel>());
    let mounted = core.commit().expect("standalone mounted");
    let texts: Vec<String> = mounted
        .items
        .iter()
        .filter_map(|item| match item {
            MountItem::Text { text, .. } => Some(text.text.clone()),
            _ => None,
        })
        .collect();
    assert!(
        texts.iter().any(|t| t == "独立模式"),
        "expected header 独立模式 badge, got {texts:?}"
    );
    assert!(
        texts.iter().any(|t| t.contains("[独立模式]")),
        "expected diagnostics strip [独立模式] badge, got {texts:?}"
    );
    assert!(!find_all_press_nodes(&mounted.items, "打开本次日志").is_empty());

    // 2. The companion offers a redacted export instead of opening the machine log.
    // The copied summary still includes the log name without exposing its full path.
    let mut service = Snapshot {
        stage: Stage::Ready,
        runtime_mode: node::RuntimeMode::ServiceAttached {
            service_name: "MioCubeService".into(),
            pipe_connected: true,
            agent_active: true,
            agent_session_id: Some(1),
        },
        code: "miocube://invite/SECRET_MUST_NOT_LEAK_SERVICE".into(),
        ..Default::default()
    };
    service.links.set_log_status(
        Some(links::LogAccess::Redacted(
            "link-2026-12-08-service.log".into(),
        )),
        Some("磁盘已满".into()),
    );

    *TEST_SNAPSHOT.lock().unwrap() = Some(service.clone());
    let mut core = Core::new(ApproxTextEngine, Size::new(Points(720.0), Points(960.0)));
    core.mount_root(&element::Root::of::<HeaderAndDiagnosticsPanel>());
    let mounted = core.commit().expect("service mode mounted");
    let texts: Vec<String> = mounted
        .items
        .iter()
        .filter_map(|item| match item {
            MountItem::Text { text, .. } => Some(text.text.clone()),
            _ => None,
        })
        .collect();
    assert!(
        texts.iter().any(|t| t == "服务模式"),
        "expected header 服务模式 badge, got {texts:?}"
    );
    assert!(
        texts.iter().any(|t| t.contains("[服务模式]")),
        "expected diagnostics strip [服务模式] badge, got {texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|t| t.contains("服务模式（MioCubeService，已连接，桌面代理在线）")),
        "expected service runtime line in diagnostics strip, got {texts:?}"
    );
    assert!(
        !find_all_press_nodes(&mounted.items, "导出脱敏日志").is_empty(),
        "the companion must offer redacted log export"
    );
    assert!(find_all_press_nodes(&mounted.items, "打开本次日志").is_empty());
    assert!(
        texts
            .iter()
            .any(|text| text.contains("日志未在记录 · 磁盘已满"))
    );

    let summary = diagnostics::Summary::from_snapshot(&service);
    assert_eq!(summary.mode_badge, "服务模式");
    assert_eq!(
        summary.log_name.as_deref(),
        Some("link-2026-12-08-service.log")
    );
    let copied = summary.to_clipboard_text();
    assert!(
        copied.contains("服务模式"),
        "copied summary must include mode: {copied}"
    );
    assert!(
        copied.contains("link-2026-12-08-service.log"),
        "copied summary should mention sanitized log filename: {copied}"
    );
    assert!(copied.contains("日志未在记录 · 磁盘已满"));
    assert!(
        !copied.contains("SECRET_MUST_NOT_LEAK_SERVICE") && !copied.contains("ProgramData"),
        "copied summary must not leak secrets or raw directory paths: {copied}"
    );
}

#[test]
fn settings_service_exit_tracks_the_callers_local_access_tier() {
    use miocube_types::host_ipc::LocalApiAccessTier;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SNAPSHOT: Mutex<Option<Snapshot>> = Mutex::new(None);
    static WORKER: OnceLock<Worker> = OnceLock::new();
    static EXITS: AtomicUsize = AtomicUsize::new(0);

    #[component]
    fn ExitSettings() -> impl IntoElement {
        let worker = WORKER.get_or_init(|| {
            let (sender, _) = tokio::sync::mpsc::unbounded_channel();
            Worker {
                sender,
                state: Arc::new(Mutex::new(Snapshot::default())),
                #[cfg(all(windows, feature = "host-runtime"))]
                active_client: Default::default(),
            }
        });
        let ui = Ui::new(worker, SNAPSHOT.lock().unwrap().clone().unwrap());
        crate::settings_v3::settings_page(
            ui,
            crate::settings_v3::SettingsCallbacks {
                set_close_to_tray: None,
                close_interface: None,
                open_logs: Rc::new(|| {}),
                quit: Some(Rc::new(|| {
                    EXITS.fetch_add(1, Ordering::Relaxed);
                })),
                open_diagnostics: Rc::new(|| {}),
                open_safety: Rc::new(|| {}),
            },
            ui.close_to_tray,
            ui.netcheck_expanded,
        )
    }

    for (service, tier, enabled) in [
        (true, Some(LocalApiAccessTier::ReadOnly), false),
        (true, Some(LocalApiAccessTier::Operator), true),
        (true, Some(LocalApiAccessTier::Admin), true),
        (true, None, false),
        (false, None, true),
    ] {
        let (runtime_mode, label) = if service {
            (
                node::RuntimeMode::ServiceAttached {
                    service_name: "MioCubeService".into(),
                    pipe_connected: true,
                    agent_active: true,
                    agent_session_id: Some(1),
                },
                "退出应用（仅保持底层连接）",
            )
        } else {
            (node::RuntimeMode::Standalone, "退出 MioCube")
        };
        *SNAPSHOT.lock().unwrap() = Some(Snapshot {
            runtime_mode,
            service_access_tier: tier,
            ..Snapshot::default()
        });

        let mut core = Core::new(ApproxTextEngine, Size::new(Points(720.0), Points(960.0)));
        core.set_content_culling(false);
        core.mount_root(&element::Root::of::<ExitSettings>());
        let mounted = core.commit().expect("settings mounted");
        let button = find_accessible_view(&mounted.items, label);
        assert!(
            mounted.items.iter().any(|item| matches!(
                item, MountItem::ViewProps { id, props, .. }
                    if *id == button && props.accessibility.state.disabled == !enabled
            )),
            "wrong exit button state for service={service}, tier={tier:?}"
        );
        assert_eq!(
            mounted.items.iter().any(|item| matches!(
                item, MountItem::Text { text, .. }
                    if text.text.contains("Operator") && text.text.contains("联系本机管理员委派")
            )),
            tier == Some(LocalApiAccessTier::ReadOnly)
        );
        let exits = EXITS.load(Ordering::Relaxed);
        let _ = core.component_event(button, EventKind::Press, &EventPayload::None);
        assert_eq!(EXITS.load(Ordering::Relaxed), exits + usize::from(enabled));
    }
}

#[test]
fn tray_menu_labels_distinguish_service_mode_from_standalone() {
    use crate::TrayMenuAction::*;
    for (paused, network) in [
        (false, ("暂停节点（断开连接）", PauseNetwork)),
        (true, ("恢复节点（重新连接）", ResumeNetwork)),
    ] {
        assert_eq!(
            crate::tray_menu_descriptors(true, paused),
            [
                ("打开 MioCube", Open),
                ("连接体检", OpenDiag),
                network,
                ("启动后台服务（需要管理员）", StartService),
                ("停止后台服务（需要管理员）", StopService),
                ("退出应用（仅保持底层连接）", Quit),
            ]
        );
        assert_eq!(
            crate::tray_menu_labels(false, paused),
            ["打开 MioCube", "连接体检", "退出 MioCube"]
        );
    }
}

#[test]
fn service_attached_ctrl_alt_del_dispatch_and_service_mode_badge() {
    static TEST_SNAPSHOT: Mutex<Option<Snapshot>> = Mutex::new(None);
    static WORKER: OnceLock<Worker> = OnceLock::new();
    static ACTIONS: Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<crate::node::Submission>>> =
        Mutex::new(None);

    #[component]
    fn ServiceStreamPanel() -> impl IntoElement {
        let snapshot = TEST_SNAPSHOT.lock().unwrap().clone().unwrap_or_default();
        let worker = WORKER.get_or_init(|| {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            *ACTIONS.lock().unwrap() = Some(receiver);
            Worker {
                sender,
                state: Arc::new(Mutex::new(Snapshot::default())),
                #[cfg(all(windows, feature = "host-runtime"))]
                active_client: Default::default(),
            }
        });
        let ui = Ui::new(worker, with_local_member(snapshot));
        ui.navigate(Route::Stream);
        ui.screen_region()
    }

    let mut snap = Snapshot {
        stage: Stage::Ready,
        runtime_mode: node::RuntimeMode::ServiceAttached {
            service_name: "MioCubeService".into(),
            pipe_connected: true,
            agent_active: true,
            agent_session_id: Some(1),
        },
        ..Default::default()
    };
    snap.desktop_stream
        .set_test_viewing(Some("peer-service-01".into()));
    *TEST_SNAPSHOT.lock().unwrap() = Some(snap);

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(720.0), Points(960.0)));
    core.mount_root(&element::Root::of::<ServiceStreamPanel>());
    let mounted = core.commit().expect("service stream panel mounted");
    let texts: Vec<String> = mounted
        .items
        .iter()
        .filter_map(|item| match item {
            MountItem::Text { text, .. } => Some(text.text.clone()),
            _ => None,
        })
        .collect();
    assert!(
        texts.iter().any(|t| t == "服务模式"),
        "expected 服务模式 in desktop stream diagnostics, got {texts:?}"
    );
    let target = find_press_node(&mounted.items, "发送 Ctrl+Alt+Del");
    assert!(core.component_event(target, EventKind::Press, &EventPayload::None));
    let mut actions = ACTIONS.lock().unwrap();
    let rx = actions.as_mut().expect("action receiver");
    assert!(matches!(
        rx.try_recv().expect("SendCtrlAltDel emitted").action,
        Action::DesktopStream(desktop_stream::Action::SendCtrlAltDel)
    ));
}

#[cfg(feature = "host-runtime")]
#[test]
fn service_attached_worker_quit_keeps_service_running_and_supports_reattach() {
    use miocube_native::desktop_stream::SasDispatcher;
    use miocube_native::windows_service::AgentBridgeHub;
    use miocube_native::windows_service::config::ServiceConfig;
    use miocube_native::windows_service::leases::LeaseRegistry;
    use miocube_native::windows_service::user_bridge::{
        ProxiedViewerSession, ServiceLinkLog, UserBridgeCancellationToken as CancellationToken,
        UserBridgeHub, UserControlBackend, UserViewerOpenFailure, UserViewerSessionOpener,
    };
    use miocube_native::windows_service::user_protocol::{
        DesktopStreamHostStatusDto, MemberRoleDto, ServiceDeviceDto, ServiceNodeStage,
        ServiceRuntimeSnapshot, ServiceUiSnapshot, UserControlRequest, UserControlResponse,
        UserControlServerMessage,
    };
    use miocube_types::desktop_stream::{CtrlAltDelOutcome, StreamSettings, ViewerPrefsPatch};
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};

    use miocube_native::recovery_card::RecoveryCard;

    const PASSPHRASE: &str = "test recovery card passphrase";
    const REDACTED_LOG: &str = "link ready\n[redacted]\n";

    struct StubBackend {
        host_enabled: AtomicBool,
        host_mute_enabled: AtomicBool,
        suspended_on_quit: AtomicBool,
        card: RecoveryCard,
        return_plaintext: AtomicBool,
        replaced: AtomicBool,
        mark_exported: AtomicBool,
        card_path: PathBuf,
        service_log: PathBuf,
    }

    impl UserControlBackend for StubBackend {
        fn handle_request<'a>(
            &'a self,
            request: UserControlRequest,
            runtime: ServiceRuntimeSnapshot,
            _event_tx: tokio::sync::mpsc::Sender<UserControlServerMessage>,
            _conn_cancel: CancellationToken,
        ) -> Pin<Box<dyn Future<Output = UserControlResponse> + Send + 'a>> {
            Box::pin(async move {
                match request {
                    UserControlRequest::GetUiSnapshot => UserControlResponse::UiSnapshot {
                        snapshot: Box::new(ServiceUiSnapshot {
                            notifications: Default::default(),
                            runtime: ServiceRuntimeSnapshot {
                                run_id: Some(miocube_types::host_ipc::NodeRunId([1; 16])),
                                link_log: miocube_types::host_ipc::LinkLogStatusDto {
                                    readable_path: Some(self.service_log.clone()),
                                    writer: miocube_types::host_ipc::LinkLogWriterState::Recording,
                                },
                                ..runtime
                            },
                            stage: ServiceNodeStage::Ready,
                            node_id: Some(if self.replaced.load(Ordering::Acquire) {
                                "replacement-node".into()
                            } else {
                                "local-service-node".into()
                            }),
                            network_anchor: Some(self.card.anchor().into()),
                            display_name: Some("Service PC".into()),
                            has_device_alias: true,
                            administrator: true,
                            holds_genesis: true,
                            pairing_code: None,
                            devices: vec![ServiceDeviceDto {
                                id: "local-service-node".into(),
                                name: Some("Service PC".into()),
                                current: true,
                                role: MemberRoleDto::Administrator,
                                online: true,
                            }],
                            requests: Vec::new(),
                            links: None,
                            files: None,
                            desktop_input: None,
                            desktop_stream: Some(DesktopStreamHostStatusDto {
                                enabled: self.host_enabled.load(Ordering::Acquire),
                                host_ready: true,
                                allowed: Vec::new(),
                                viewer: None,
                                encoder: None,
                                encoder_backend: None,
                                route: None,
                                audio_state: None,
                                host_muted: self.host_mute_enabled.load(Ordering::Acquire),
                                host_mute_enabled: self.host_mute_enabled.load(Ordering::Acquire),
                                last_issue: None,
                            }),
                            clipboard: None,
                            last_error: None,
                        }),
                    },
                    UserControlRequest::SetDesktopStreamHostEnabled { enabled } => {
                        self.host_enabled.store(enabled, Ordering::Release);
                        UserControlResponse::Ok
                    }
                    UserControlRequest::SetDesktopStreamHostMuteEnabled { enabled } => {
                        self.host_mute_enabled.store(enabled, Ordering::Release);
                        UserControlResponse::Ok
                    }
                    UserControlRequest::SuspendDesktopAppsForTrayExit => {
                        self.suspended_on_quit.store(true, Ordering::Release);
                        UserControlResponse::Ok
                    }
                    UserControlRequest::ExportRecoveryCard { passphrase } => {
                        assert_eq!(passphrase, PASSPHRASE);
                        let card_text = if self.return_plaintext.load(Ordering::Acquire) {
                            self.card.export_paper(
                                miocube_native::recovery_card::PlaintextPaperConfirmation::Confirmed,
                            ).to_string()
                        } else {
                            self.card.export_encrypted(&passphrase).unwrap()
                        };
                        UserControlResponse::RecoveryCard {
                            card_text,
                            origin: miocube_types::host_ipc::RecoveryExportOrigin([7; 16]),
                        }
                    }
                    UserControlRequest::MarkRecoveryExported { origin } => {
                        assert_eq!(origin.0, [7; 16]);
                        assert!(
                            self.card_path.is_file(),
                            "mark must follow a successful write"
                        );
                        self.mark_exported.store(true, Ordering::Release);
                        UserControlResponse::Ok
                    }
                    UserControlRequest::ExportRedactedServiceLog { max_bytes } => {
                        assert_eq!(max_bytes, Some(256 * 1024));
                        UserControlResponse::RedactedLog {
                            text: REDACTED_LOG.into(),
                        }
                    }
                    _ => UserControlResponse::Ok,
                }
            })
        }

        fn force_release_desktop_input(&self) {}
    }

    struct NoopViewerOpener;
    impl UserViewerSessionOpener for NoopViewerOpener {
        fn open<'a>(
            &'a self,
            _peer: miocube_native::windows_service::user_bridge::VerifyingKey,
            _settings: StreamSettings,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<ProxiedViewerSession, UserViewerOpenFailure>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async {
                Err(UserViewerOpenFailure {
                    message: "unused in control test".to_owned(),
                    issue: None,
                    retryable: false,
                })
            })
        }
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("test tokio runtime");

    struct NoopSas;
    impl SasDispatcher for NoopSas {
        fn send_ctrl_alt_del(&self) -> (CtrlAltDelOutcome, Option<String>) {
            (CtrlAltDelOutcome::Sent, None)
        }
    }

    let service_log = PathBuf::from(r"C:\ProgramData\MioCube\logs\link-2026-12-08-reattach.log");
    let config = ServiceConfig::new(Some("MioCubeServiceTest".into()), None)
        .expect("valid test service config");
    let leases = LeaseRegistry::new();
    let agent_hub = AgentBridgeHub::new(Arc::new(NoopSas));
    let temp_dir =
        std::env::temp_dir().join(format!("miocube-nsh-service-test-{}", std::process::id()));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let card_path = temp_dir.join("recovery-card-service.txt");
    let _ = std::fs::remove_file(&card_path);
    let backend = Arc::new(StubBackend {
        host_enabled: AtomicBool::new(false),
        host_mute_enabled: AtomicBool::new(false),
        suspended_on_quit: AtomicBool::new(false),
        card: RecoveryCard::new([7; 32], links::tests::test_network(0).genesis),
        return_plaintext: AtomicBool::new(false),
        replaced: AtomicBool::new(false),
        mark_exported: AtomicBool::new(false),
        card_path: card_path.clone(),
        service_log,
    });
    let hub = UserBridgeHub::new(
        config,
        agent_hub,
        leases.clone(),
        ServiceLinkLog::Inactive,
        backend.clone(),
        Arc::new(NoopViewerOpener),
    );
    let service_shutdown = CancellationToken::new();

    // 1. Attach Companion UI #1 to background service over duplex pipe.
    let (control_1, server_task_1) = rt
        .block_on(hub.connect_control_duplex(5101, 1, service_shutdown.clone()))
        .expect("connect companion #1");

    let worker_1 = Worker::start_with_service_control_for_test(
        temp_dir.clone(),
        "MioCubeServiceTest".into(),
        control_1,
    );

    // Wait for initial service snapshot refresh.
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        let snap = worker_1.state.lock().unwrap().clone();
        if snap.stage == Stage::Ready
            && matches!(
                snap.runtime_mode,
                node::RuntimeMode::ServiceAttached {
                    pipe_connected: true,
                    ..
                }
            )
        {
            assert!(matches!(
                snap.links.log_access(),
                Some(links::LogAccess::Redacted(name)) if name == "link-2026-12-08-reattach.log"
            ));
            assert_eq!(snap.display_name.as_deref(), Some("Service PC"));
            assert!(
                snap.devices
                    .iter()
                    .any(|dev| dev.id == "local-service-node" && dev.own && dev.administrator),
                "MemberRoleDto::Administrator must map to Device::administrator == true"
            );
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for companion #1 service snapshot, stage={:?} mode={:?}",
            snap.stage,
            snap.runtime_mode
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // Toggle stream host via Companion UI #1 and confirm state persisted in background service.
    worker_1
        .submit(
            worker_1.observed_scope(),
            Action::DesktopStream(desktop_stream::Action::HostEnabled(true)),
        )
        .expect("send HostEnabled");
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while !backend.host_enabled.load(Ordering::Acquire) {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for HostEnabled RPC on service"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // The worker must reject empty input before requesting ciphertext, and must
    // only mark a successful write. The fake host uses the real encrypted format.
    let prepare = |passphrase: &str| {
        let (receipt, prepared) = tokio::sync::oneshot::channel();
        worker_1
            .submit(
                worker_1.observed_scope(),
                Action::PrepareRecoveryFile {
                    passphrase: passphrase.to_owned().into(),
                    receipt,
                },
            )
            .expect("request encrypted recovery file");
        rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(15), prepared)
                .await
                .expect("recovery preparation timeout")
                .expect("encrypted recovery file")
        })
    };
    let deliver = |destination, file| {
        rt.block_on(async {
            let (receipt, result) = tokio::sync::oneshot::channel();
            worker_1
                .submit(
                    worker_1.observed_scope(),
                    Action::SaveRecoveryFile {
                        file,
                        destination,
                        receipt,
                    },
                )
                .expect("send recovery file destination");
            tokio::time::timeout(Duration::from_secs(15), result)
                .await
                .expect("recovery export timeout")
                .expect("recovery export receipt")
        })
    };
    let export = |destination, passphrase: &str| deliver(destination, prepare(passphrase)?);
    assert_eq!(
        export(card_path.clone(), ""),
        Err(node::RECOVERY_PASSPHRASE_REQUIRED.into())
    );
    assert!(!card_path.exists());

    backend.return_plaintext.store(true, Ordering::Release);
    assert!(export(card_path.clone(), PASSPHRASE).is_err());
    assert!(!card_path.exists());
    assert!(!backend.mark_exported.load(Ordering::Acquire));
    backend.return_plaintext.store(false, Ordering::Release);

    assert!(export(temp_dir.clone(), PASSPHRASE).is_err());
    assert!(!backend.mark_exported.load(Ordering::Acquire));

    let file = prepare(PASSPHRASE).unwrap();
    backend.replaced.store(true, Ordering::Release);
    let stale = temp_dir.join("old-service-card.txt");
    let _ = std::fs::remove_file(&stale);
    assert!(deliver(stale.clone(), file).is_err());
    assert!(stale.is_file());
    assert!(!backend.mark_exported.load(Ordering::Acquire));
    backend.replaced.store(false, Ordering::Release);

    export(card_path.clone(), PASSPHRASE).unwrap();
    assert!(backend.mark_exported.load(Ordering::Acquire));
    let text = std::fs::read_to_string(&card_path).unwrap();
    assert!(RecoveryCard::import(&text, None).is_err());
    let card = RecoveryCard::import_encrypted(&text, PASSPHRASE).unwrap();
    assert_eq!(card.anchor(), backend.card.anchor());

    // Only the service can read the machine log. The companion writes the IPC
    // response to a user path; the advertised machine log need not exist here.
    let log_path = temp_dir.join("redacted.log");
    let (receipt, result) = tokio::sync::oneshot::channel();
    worker_1
        .submit(
            worker_1.observed_scope(),
            Action::ExportDiagnosticLog {
                path: log_path.clone(),
                receipt,
            },
        )
        .expect("send log export");
    rt.block_on(async { tokio::time::timeout(Duration::from_secs(3), result).await })
        .expect("log export timeout")
        .expect("log export receipt")
        .expect("write redacted log");
    assert_eq!(std::fs::read_to_string(log_path).unwrap(), REDACTED_LOG);

    // Toggle host auto-mute via Companion UI #1: must propagate to Session 0 and NOT write
    // `host_mute_enabled` into per-user `%APPDATA%` ViewerPrefsStore.
    worker_1
        .submit(
            worker_1.observed_scope(),
            Action::DesktopStream(desktop_stream::Action::UpdatePrefs(
                ViewerPrefsPatch::HostMuteEnabled(true),
            )),
        )
        .expect("send HostMuteEnabled");
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while !backend.host_mute_enabled.load(Ordering::Acquire) {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for SetDesktopStreamHostMuteEnabled RPC on service"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let local_prefs_path = temp_dir.join("desktop-stream-viewer-prefs.json");
    assert!(
        !local_prefs_path.exists(),
        "HostMuteEnabled in ServiceAttached mode must not persist into per-user ViewerPrefsStore"
    );

    // 2. Explicit quit suspends desktop apps before releasing Conn #1:
    //    must cleanly release UserCompanion lease WITHOUT stopping background service!
    let (quit_tx, quit_rx) = tokio::sync::oneshot::channel();
    worker_1
        .submit(worker_1.observed_scope(), Action::Quit(quit_tx))
        .expect("send Quit #1");
    let quit_res = rt
        .block_on(async { tokio::time::timeout(Duration::from_secs(3), quit_rx).await })
        .expect("quit timeout")
        .expect("quit oneshot");
    assert_eq!(quit_res, Ok(()));
    assert!(backend.suspended_on_quit.load(Ordering::Acquire));
    let _ =
        rt.block_on(async { tokio::time::timeout(Duration::from_secs(2), server_task_1).await });

    assert!(
        !service_shutdown.is_cancelled(),
        "quitting UI must NOT cancel or stop the background service"
    );
    assert_eq!(
        leases.active_user_companion(),
        None,
        "quitting UI must release its UserCompanion lease"
    );
    assert!(
        backend.host_enabled.load(Ordering::Acquire),
        "background service state must persist after UI exits"
    );

    // 3. Re-attach Companion UI #2 and verify immediate refresh sees preserved service state.
    let (control_2, server_task_2) = rt
        .block_on(hub.connect_control_duplex(5102, 1, service_shutdown.clone()))
        .expect("re-attach companion #2");
    let worker_2 = Worker::start_with_service_control_for_test(
        temp_dir.clone(),
        "MioCubeServiceTest".into(),
        control_2,
    );

    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        let snap = worker_2.state.lock().unwrap().clone();
        if snap.stage == Stage::Ready && snap.desktop_stream.host_enabled() {
            assert!(matches!(
                snap.links.log_access(),
                Some(links::LogAccess::Redacted(name)) if name == "link-2026-12-08-reattach.log"
            ));
            assert_eq!(leases.active_user_companion(), Some((5102, 1)));
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for companion #2 re-attach snapshot, stage={:?} mode={:?}",
            snap.stage,
            snap.runtime_mode
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    let (quit2_tx, quit2_rx) = tokio::sync::oneshot::channel();
    worker_2
        .submit(worker_2.observed_scope(), Action::Quit(quit2_tx))
        .expect("send Quit #2");
    let _ = rt.block_on(async { tokio::time::timeout(Duration::from_secs(2), quit2_rx).await });
    service_shutdown.cancel();
    let _ =
        rt.block_on(async { tokio::time::timeout(Duration::from_secs(2), server_task_2).await });
    let _ = std::fs::remove_dir_all(temp_dir);
}

#[cfg(all(feature = "host-runtime", target_os = "linux"))]
#[test]
fn copied_and_scanned_invitation_decode_without_launcher_normalization() {
    use miocube_native::{native_client::ClientInvitation, native_network::NativeNetwork};
    static LINK: OnceLock<String> = OnceLock::new();
    static QR: OnceLock<String> = OnceLock::new();

    #[component]
    fn Invitation() -> impl IntoElement {
        network_v3::invitation_dialog(
            signal(Snapshot {
                code: LINK.get().unwrap().clone(),
                ..Default::default()
            }),
            Rc::new(|_| {}),
            QrCallbacks {
                image: Some(|text| {
                    let (size, pixels) = code_pixels(text).unwrap();
                    let gray: Vec<_> = pixels.chunks_exact(4).map(|rgba| rgba[0]).collect();
                    QR.get_or_init(|| decode_qr(size as usize, size as usize, &gray).unwrap());
                    None
                }),
                decode: None,
            },
            signal(String::new()),
            || {},
            UiPalette::light(),
        )
    }

    let dir = std::env::temp_dir().join(format!("miocube-invitation-ui-{}", std::process::id()));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    std::fs::create_dir(&dir).unwrap();
    let invitation = runtime.block_on(async {
        let issuer = NativeNetwork::create(dir.join("issuer")).await.unwrap();
        let invitation = issuer.manual_invitation().unwrap();
        issuer.close().await;
        invitation
    });
    let _ = std::fs::remove_dir_all(dir);
    let original = ClientInvitation::new(
        invitation.encode(),
        invitation.contact.into(),
        None,
        Default::default(),
    )
    .unwrap();
    let link = LINK.get_or_init(|| original.text().unwrap());
    let mut core = Core::new(ApproxTextEngine, Size::new(Points(960.), Points(900.)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<Invitation>());
    let mounted = core.commit().unwrap();
    let copy = find_press_node(&mounted.items, "复制完整邀请链接");
    assert!(core.component_event(copy, EventKind::Press, &EventPayload::None));
    let result = core.commit().unwrap();
    let copied = result
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Command {
                command: nsh_core::Command::SetClipboard(value),
                ..
            } => Some(value.as_str()),
            _ => None,
        })
        .unwrap();
    for raw in [copied, QR.get().unwrap().as_str()] {
        assert!(raw == link.as_str() && valid_link(raw));
        let decoded = ClientInvitation::decode(raw.as_bytes()).unwrap();
        assert!(decoded.encode().unwrap() == original.encode().unwrap());
    }
}

#[test]
fn launcher_alias_is_accepted_on_input_only() {
    assert_eq!(
        normalize_link("miocube-onboarding://invite/example"),
        "miocube://invite/example"
    );
    assert!(valid_link(&normalize_link("miocube://pair/example")));
    assert!(!valid_link("https://example.com/"));
}

#[test]
fn android_recovery_staging_paths_are_unique_and_cleanup_removes_stale_plaintext() {
    let dir = std::env::temp_dir().join(format!(
        "miocube-recovery-staging-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create staging test dir");

    let first = recovery_staging::next_staging_path(&dir);
    let second = recovery_staging::next_staging_path(&dir);
    assert_ne!(
        first, second,
        "each recovery export must use a unique staging path"
    );

    let legacy = dir.join("MioCube-恢复卡.txt");
    let unrelated = dir.join("keep.txt");
    std::fs::write(&legacy, "old-card").expect("write legacy card");
    std::fs::write(&first, "card-1").expect("write first staging card");
    std::fs::write(&second, "card-2").expect("write second staging card");
    std::fs::write(&unrelated, "keep").expect("write unrelated file");

    recovery_staging::remove_legacy_card(&dir);
    assert!(!legacy.exists(), "legacy recovery card must be removed");
    assert!(first.exists() && second.exists() && unrelated.exists());

    std::fs::write(&legacy, "old-card-again").expect("recreate legacy card");
    recovery_staging::cleanup_stale_staging_files(&dir);
    assert!(!legacy.exists(), "cleanup must remove legacy card");
    assert!(!first.exists(), "cleanup must remove first staging card");
    assert!(!second.exists(), "cleanup must remove second staging card");
    assert!(unrelated.exists(), "cleanup must preserve unrelated files");

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(feature = "host-runtime")]
#[tokio::test]
async fn android_document_result_commits_only_a_delivered_card_from_the_current_runtime() {
    use miocube_native::{native_client::NativeClient, recovery_card::RecoveryCard};
    use recovery_document::{Document, SaveSlot};
    use std::net::Ipv4Addr;

    const PASSWORD: &str = "Android document export passphrase";
    let dir = std::env::temp_dir().join(format!("miocube-document-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let node_dir = dir.join("node");
    let client = NativeClient::create_named(&node_dir, Ipv4Addr::LOCALHOST, None)
        .await
        .unwrap();
    let mut slot = SaveSlot::new();
    let destination = dir.join("system-document.txt");

    async fn stage(
        client: &NativeClient,
        directory: &std::path::Path,
        slot: &mut SaveSlot,
    ) -> (String, tokio::sync::oneshot::Receiver<Result<(), String>>) {
        let (ciphertext, origin) = client.prepare_recovery_file(PASSWORD).await.unwrap();
        let file = node::PreparedRecoveryFile {
            ciphertext,
            #[cfg(target_os = "android")]
            android_client: std::sync::Weak::new(),
            origin: node::RecoveryFileOrigin::Standalone(origin),
        };
        let (receipt, result) = tokio::sync::oneshot::channel();
        let doc = Document::stage(directory, file, receipt).unwrap();
        let key = doc.key().to_owned();
        slot.open(doc).unwrap();
        (key, result)
    }

    let (cancelled, result) = stage(&client, &dir, &mut slot).await;
    let private = slot.claim(&cancelled).unwrap().to_owned();
    assert_eq!(client.status().await.recovery_exported, Some(false));
    slot.completed(&cancelled)
        .unwrap()
        .complete(false, Some(&client))
        .await;
    assert!(result.await.unwrap().is_err());
    assert!(!private.exists());
    assert_eq!(client.status().await.recovery_exported, Some(false));

    let (key, result) = stage(&client, &dir, &mut slot).await;
    let private = slot.claim(&key).unwrap().to_owned();
    assert!(slot.completed(&cancelled).is_none());
    slot.cancel_unclaimed(&key); // Closing the form cannot cancel a claimed document.
    std::fs::copy(&private, &destination).unwrap();
    client.close().await.unwrap();
    let client = NativeClient::open(&node_dir, Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    slot.completed(&key)
        .unwrap()
        .complete(true, Some(&client))
        .await;
    assert!(result.await.unwrap().is_err());
    assert!(!private.exists());
    assert_eq!(client.status().await.recovery_exported, Some(false));

    let (key, closed_form) = stage(&client, &dir, &mut slot).await;
    let private = slot.claim(&key).unwrap().to_owned();
    drop(closed_form);
    std::fs::copy(&private, &destination).unwrap();
    slot.completed(&key)
        .unwrap()
        .complete(true, Some(&client))
        .await;
    assert!(!private.exists());
    let card = std::fs::read_to_string(&destination).unwrap();
    assert!(RecoveryCard::import(&card, None).is_err());
    assert!(RecoveryCard::import_encrypted(&card, PASSWORD).is_ok());
    let status = client.status().await;
    assert_eq!(status.recovery_exported, Some(true));
    assert!(!status.recovery_saved);

    let (key, result) = stage(&client, &dir, &mut slot).await;
    assert!(slot.claim(&key).is_some());
    slot.completed(&key)
        .unwrap()
        .complete(false, Some(&client))
        .await;
    assert!(result.await.unwrap().is_err());
    assert_eq!(client.status().await.recovery_exported, Some(true));
    client.close().await.unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(feature = "host-runtime")]
#[test]
fn service_snapshot_refresh_does_not_reorder_stale_errors_or_clobber_local_errors() {
    use miocube_native::desktop_stream::SasDispatcher;
    use miocube_native::windows_service::AgentBridgeHub;
    use miocube_native::windows_service::config::ServiceConfig;
    use miocube_native::windows_service::leases::LeaseRegistry;
    use miocube_native::windows_service::user_bridge::{
        ProxiedViewerSession, ServiceLinkLog, UserBridgeCancellationToken as CancellationToken,
        UserBridgeHub, UserControlBackend, UserViewerOpenFailure, UserViewerSessionOpener,
    };
    use miocube_native::windows_service::user_protocol::{
        MemberRoleDto, ServiceDeviceDto, ServiceNodeStage, ServiceRuntimeSnapshot,
        ServiceUiSnapshot, UserControlRequest, UserControlResponse, UserControlServerMessage,
    };
    use miocube_types::desktop_stream::{CtrlAltDelOutcome, StreamSettings};
    use miocube_types::host_ipc::{LinkLogStatusDto, LinkLogWriterState};
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct DiagnosticBackend {
        remote_error: Mutex<Option<String>>,
        link_log: Mutex<LinkLogStatusDto>,
        fail_ack: AtomicBool,
        poll_count: AtomicUsize,
    }

    impl UserControlBackend for DiagnosticBackend {
        fn handle_request<'a>(
            &'a self,
            request: UserControlRequest,
            runtime: ServiceRuntimeSnapshot,
            _event_tx: tokio::sync::mpsc::Sender<UserControlServerMessage>,
            _conn_cancel: CancellationToken,
        ) -> Pin<Box<dyn Future<Output = UserControlResponse> + Send + 'a>> {
            Box::pin(async move {
                match request {
                    UserControlRequest::GetUiSnapshot => {
                        self.poll_count.fetch_add(1, Ordering::AcqRel);
                        UserControlResponse::UiSnapshot {
                            snapshot: Box::new(ServiceUiSnapshot {
                                notifications: Default::default(),
                                runtime: ServiceRuntimeSnapshot {
                                    run_id: Some(miocube_types::host_ipc::NodeRunId([2; 16])),
                                    link_log: self.link_log.lock().unwrap().clone(),
                                    ..runtime
                                },
                                stage: ServiceNodeStage::Ready,
                                node_id: Some("local-service-node".into()),
                                network_anchor: None,
                                display_name: Some("Service PC".into()),
                                has_device_alias: true,
                                administrator: true,
                                holds_genesis: true,
                                pairing_code: None,
                                devices: vec![ServiceDeviceDto {
                                    id: "local-service-node".into(),
                                    name: Some("Service PC".into()),
                                    current: true,
                                    role: MemberRoleDto::Administrator,
                                    online: true,
                                }],
                                requests: Vec::new(),
                                links: None,
                                files: None,
                                desktop_input: None,
                                desktop_stream: None,
                                clipboard: None,
                                last_error: self.remote_error.lock().unwrap().clone(),
                            }),
                        }
                    }
                    UserControlRequest::AcknowledgeRecoverySaved => {
                        if self.fail_ack.load(Ordering::Acquire) {
                            UserControlResponse::Error {
                                message: "本地动作失败".into(),
                            }
                        } else {
                            UserControlResponse::Ok
                        }
                    }
                    _ => UserControlResponse::Ok,
                }
            })
        }

        fn force_release_desktop_input(&self) {}
    }

    struct NoopViewerOpener;
    impl UserViewerSessionOpener for NoopViewerOpener {
        fn open<'a>(
            &'a self,
            _peer: miocube_native::windows_service::user_bridge::VerifyingKey,
            _settings: StreamSettings,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<ProxiedViewerSession, UserViewerOpenFailure>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async {
                Err(UserViewerOpenFailure {
                    message: "unused".to_owned(),
                    issue: None,
                    retryable: false,
                })
            })
        }
    }

    struct NoopSas;
    impl SasDispatcher for NoopSas {
        fn send_ctrl_alt_del(&self) -> (CtrlAltDelOutcome, Option<String>) {
            (CtrlAltDelOutcome::Sent, None)
        }
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("test tokio runtime");

    let config = ServiceConfig::new(Some("MioCubeDiagTest".into()), None)
        .expect("valid test service config");
    let leases = LeaseRegistry::new();
    let agent_hub = AgentBridgeHub::new(Arc::new(NoopSas));
    let backend = Arc::new(DiagnosticBackend {
        remote_error: Mutex::new(Some("远端服务旧错误".to_owned())),
        link_log: Mutex::new(LinkLogStatusDto {
            readable_path: Some("initial.log".into()),
            writer: LinkLogWriterState::Failed {
                error: "远端日志旧错误".into(),
            },
        }),
        fail_ack: AtomicBool::new(true),
        poll_count: AtomicUsize::new(0),
    });
    let hub = UserBridgeHub::new(
        config,
        agent_hub,
        leases,
        ServiceLinkLog::Inactive,
        backend.clone(),
        Arc::new(NoopViewerOpener),
    );
    let shutdown = CancellationToken::new();
    let (control, server_task) = rt
        .block_on(hub.connect_control_duplex(5201, 1, shutdown.clone()))
        .expect("connect diagnostic companion");

    let temp_dir =
        std::env::temp_dir().join(format!("miocube-nsh-diag-test-{}", std::process::id()));
    let worker = Worker::start_with_service_control_for_test(
        temp_dir.clone(),
        "MioCubeDiagTest".into(),
        control,
    );

    // 1. Wait for initial remote error + log error to appear.
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let (initial_remote_seq, initial_log_seq) = loop {
        let snap = worker.state.lock().unwrap().clone();
        if let (Some(remote), Some(log_err)) = (
            snap.service_last_error.as_ref(),
            snap.links.diagnostic(&snap.devices).latest_error,
        ) {
            assert_eq!(remote.text, "远端服务旧错误");
            assert_eq!(log_err.text, "远端日志旧错误");
            assert!(
                matches!(snap.links.log_access(), Some(links::LogAccess::Redacted(name)) if name == "initial.log")
            );
            break (remote.seq, log_err.seq);
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for initial service diagnostics"
        );
        std::thread::sleep(Duration::from_millis(20));
    };

    // 2. Trigger a newer local action error and wait for subsequent service polls.
    let polls_before = backend.poll_count.load(Ordering::Acquire);
    worker
        .submit(worker.observed_scope(), Action::RecoverySaved)
        .expect("send failing RecoverySaved");
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        let snap = worker.state.lock().unwrap().clone();
        let polls = backend.poll_count.load(Ordering::Acquire);
        if snap.last_error.as_ref().map(|e| e.text.as_str()) == Some("本地动作失败")
            && polls >= polls_before + 3
        {
            assert_eq!(
                snap.service_last_error.as_ref().map(|e| e.seq),
                Some(initial_remote_seq),
                "repeated remote snapshot error must not allocate a newer seq"
            );
            assert_eq!(
                snap.links
                    .diagnostic(&snap.devices)
                    .latest_error
                    .map(|e| e.seq),
                Some(initial_log_seq),
                "repeated service log error must not allocate a newer seq"
            );
            assert_eq!(
                diagnostics::Summary::from_snapshot(&snap)
                    .last_error
                    .as_deref(),
                Some("本地动作失败"),
                "stale service errors must not overtake newer local error"
            );
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for local action error + repeated polls"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // 3. A healthy new writer supersedes the failed writer. Switching log
    //    paths must not clear the unrelated local action error.
    *backend.remote_error.lock().unwrap() = None;
    *backend.link_log.lock().unwrap() = LinkLogStatusDto {
        readable_path: Some("next.log".into()),
        writer: LinkLogWriterState::Recording,
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        let snap = worker.state.lock().unwrap().clone();
        if matches!(snap.links.log_access(), Some(links::LogAccess::Redacted(name)) if name == "next.log")
            && snap.service_last_error.is_none()
            && snap.links.diagnostic(&snap.devices).latest_error.is_none()
        {
            assert_eq!(
                diagnostics::Summary::from_snapshot(&snap)
                    .last_error
                    .as_deref(),
                Some("本地动作失败"),
                "clearing remote diagnostics must preserve local action error"
            );
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for cleared remote diagnostics"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // 4. Succeeding local action clears local error so summary reports no error.
    backend.fail_ack.store(false, Ordering::Release);
    worker
        .submit(worker.observed_scope(), Action::RecoverySaved)
        .expect("send succeeding RecoverySaved");
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        let snap = worker.state.lock().unwrap().clone();
        if diagnostics::Summary::from_snapshot(&snap)
            .last_error
            .is_none()
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for local error clear"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    let (quit_tx, quit_rx) = tokio::sync::oneshot::channel();
    worker
        .submit(worker.observed_scope(), Action::Quit(quit_tx))
        .expect("send Quit");
    let _ = rt.block_on(async { tokio::time::timeout(Duration::from_secs(2), quit_rx).await });
    shutdown.cancel();
    let _ = rt.block_on(async { tokio::time::timeout(Duration::from_secs(2), server_task).await });
    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[test]
fn android_vpn_runtime_owns_running_and_reauthorization() {
    use miocube_types::virtual_network::{VirtualNetworkRuntimeDto, VpnAuthorizationState};
    use network_v3::virtual_network::android_vpn_display;

    let status: miocube_types::virtual_network::VirtualNetworkStatusDto =
        serde_json::from_value(serde_json::json!({
            "supported": true,
            "unsupported_reason": null,
            "enabled": true,
            "running": true,
            "interface_name": null,
            "mtu": 1280,
            "pool": {"ipv4_cidr":"100.64.0.0/10", "ipv6_ula_cidr":"fd12:3456:789a::/48", "is_custom":false},
            "local_ipv4": null,
            "local_ipv6": null,
            "local_conflict_unresolved": false,
            "local_conflicts": {"ipv4":null,"ipv6":null},
            "peers": [],
            "routes": [],
            "local_physical_subnets": [],
            "active_conntrack_flows": 0,
            "active_snat_flows": 0,
            "can_edit_pool": false,
            "can_manage_routes": false,
            "guarantees_physical_precedence": false,
            "can_manage_local": true,
            "can_manage_pool": false,
            "can_approve_routes": false,
            "can_edit_remote_acl": false,
        })).unwrap();
    let mut snapshot = Snapshot {
        virtual_network_runtime: Some(VirtualNetworkRuntimeDto {
            authorization_state: VpnAuthorizationState::Revoked,
            ..Default::default()
        }),
        ..Default::default()
    };
    assert_eq!(
        android_vpn_display(snapshot.virtual_network_runtime.as_ref(), &status),
        (false, Some("系统已撤销 VPN 授权，点此重新授权"), None)
    );
    let runtime = snapshot.virtual_network_runtime.as_mut().unwrap();
    runtime.running = true;
    runtime.authorization_state = VpnAuthorizationState::NoRevocation;
    assert_eq!(
        android_vpn_display(snapshot.virtual_network_runtime.as_ref(), &status),
        (true, None, Some("接口标识待确认".into()))
    );
    assert!(!android_vpn_display(None, &status).0);
}

#[test]
fn android_via6_install_badges_do_not_gate_acceptance() {
    use miocube_types::virtual_network::{
        SubnetAcceptMode, SubnetRouteBlockReason, SubnetRouteInstallability as Install,
        SubnetRoutePreflightDto, SubnetRouteViewDto, VirtualNetworkRuntimeDto,
    };
    use network_v3::virtual_network::{android_install_label, route_accept_enabled};

    let mut route = SubnetRouteViewDto {
        route_id: "office".into(),
        site_id: 7,
        prefix: "192.168.10.0/24".into(),
        via6_prefix: "fd12:3456:789a:4601:0:7::/96".into(),
        label: None,
        primary_provider: None,
        active_provider: None,
        preferred_provider: None,
        offers: Vec::new(),
        local_accepted: false,
        accept_mode: None,
        installed: false,
        blocked_reason: None,
        overlapping_local_subnets: Vec::new(),
        bare_ipv4_preflight: SubnetRoutePreflightDto::Available,
        via6_preflight: SubnetRoutePreflightDto::Available,
    };
    for (state, expected) in [
        (Install::NotAccepted, "尚未安装"),
        (
            Install::PolicyBlocked(SubnetRouteBlockReason::LocalOverlap),
            "本地网段重叠",
        ),
        (Install::Disabled, "虚拟组网已关闭"),
        (Install::Revoked, "VPN 授权已撤销"),
        (Install::PoolConflict, "虚拟地址池冲突"),
        (Install::MissingLocalIpv4, "缺少本机 IPv4"),
        (Install::MissingLocalIpv6, "缺少本机 IPv6"),
        (Install::TunNotReady, "虚拟网卡尚未就绪"),
        (Install::Installed, "生效中"),
    ] {
        let runtime = VirtualNetworkRuntimeDto {
            routes: [
                ("other".into(), Install::Installed),
                (route.route_id.clone(), state),
            ]
            .into(),
            ..Default::default()
        };
        assert!(
            android_install_label(&runtime.routes[&route.route_id])
                .0
                .contains(expected)
        );
        assert!(route_accept_enabled(&route, SubnetAcceptMode::Via6, true));
        assert!(!route_accept_enabled(&route, SubnetAcceptMode::Via6, false));
    }
    route.via6_preflight.block(
        SubnetRouteBlockReason::SiteIdCollision,
        vec!["other".into()],
    );
    assert!(!route_accept_enabled(&route, SubnetAcceptMode::Via6, true));
}

#[test]
fn android_saved_identity_can_retry_a_failed_cold_start_in_place() {
    use crate::android_bridge::AndroidHostSnapshot;
    use node::AndroidHostState::*;
    use settings_v3::android_host_controls;

    let mut snapshot = Snapshot::default();
    for (generation, phase, client, label, action) in [
        (1, Starting, None, "正在启动", None),
        (
            1,
            Failed("节点打开失败".into()),
            None,
            "节点打开失败",
            Some(true),
        ),
        (2, Starting, None, "正在启动", None),
        (2, Running, Some(()), "运行中", Some(false)),
        (3, Stopping, None, "正在停止", None),
        (3, Stopped, None, "已停止", Some(true)),
    ] {
        snapshot.apply_android_host(
            &AndroidHostSnapshot {
                generation,
                phase: phase.clone(),
                client,
            },
            true,
            false,
        );
        assert!(snapshot.android_has_identity);
        assert_eq!(snapshot.android_host_generation, generation);
        assert_eq!(snapshot.android_host_attached, client.is_some());
        assert_eq!(snapshot.android_host_state, phase);
        match phase {
            Starting => assert_eq!(snapshot.stage, Stage::Starting),
            Failed(_) | Stopping | Stopped => assert_eq!(snapshot.stage, Stage::Down),
            Running => assert!(snapshot.android_host_attached),
        }
        assert_eq!(snapshot.network_paused, phase == Stopped);
        let (detail, control) =
            android_host_controls(&snapshot.android_host_state, snapshot.android_host_attached);
        assert!(detail.contains(label), "{detail}");
        assert_eq!(control, action);
    }
    let (detail, control) = android_host_controls(&Failed("停止清理失败".into()), false);
    assert!(detail.contains("停止清理失败"));
    assert_eq!(control, Some(true));
    assert_eq!(
        android_host_controls(&Failed("未能停止".into()), true).1,
        Some(false)
    );
}

#[test]
fn android_background_and_boot_controls_report_preference_failures() {
    use settings_v3::{ANDROID_BACKGROUND_DETAIL, android_boot_control};

    assert!(ANDROID_BACKGROUND_DETAIL.contains("关闭界面不会停止节点"));
    assert_eq!(
        android_boot_control(Some(&Ok(true)), None),
        (Some(true), None)
    );
    assert_eq!(
        android_boot_control(Some(&Ok(false)), None),
        (Some(false), None)
    );
    assert!(
        android_boot_control(Some(&Err("读取失败".into())), None)
            .1
            .unwrap()
            .contains("读取失败")
    );
    let (checked, error) = android_boot_control(Some(&Ok(true)), Some("写入失败"));
    assert_eq!(checked, Some(true));
    assert!(error.unwrap().contains("写入失败"));
}

#[test]
fn android_download_workbench_uses_only_published_names_and_locations() {
    use crate::android_bridge::downloads::{
        self, DownloadExportState, ExportViews, ExportWorker,
        tests::{CONTENT, FIRST_URI, Profile, Readback, ScriptedStore},
    };
    use shares::android_download_text;
    use std::{cell::Cell, sync::atomic::AtomicBool};

    let profile = Profile::new();
    let tasks = [profile.task("transfer")];
    let task = &tasks[0];
    let private = task.saved_receive_path().unwrap();
    let mut store = ScriptedStore::default();
    let shutdown = AtomicBool::new(false);
    let time = Cell::new(100);
    let now = || time.get();
    let views = ExportViews::default();
    let mut worker =
        ExportWorker::new(&profile.0, Some(&profile.0), views.clone(), &shutdown, &now);
    let workbench = |views: &ExportViews| {
        let snapshot = Snapshot {
            downloads_export: downloads::snapshot(views, &tasks),
            ..Snapshot::default()
        };
        let text = android_download_text(task, &snapshot).unwrap();
        assert!(text.contains(&private.display().to_string()), "{text}");
        text
    };
    let unpublished = |views: &ExportViews, label: &str| {
        let text = workbench(views);
        assert!(text.contains(label), "{text}");
        for hidden in [
            FIRST_URI,
            "name.txt",
            "name (2).txt",
            "Download/MioCube/",
            "已发布",
        ] {
            assert!(!text.contains(hidden), "{text}");
        }
        text
    };

    unpublished(&views, "等待导出");
    store.replies.push_back(Readback::Transient);
    worker.poll(&mut store, &tasks);
    let pending = unpublished(&views, "已复制 42 字节");
    assert!(pending.contains("等待确认") && pending.contains("readback unavailable"));
    assert!(matches!(&downloads::snapshot(&views, &tasks)["transfer"],
        DownloadExportState::Copied { pending_uri, confirmation: Some(_), .. } if pending_uri == FIRST_URI));
    assert_eq!(store.public[FIRST_URI], CONTENT);
    assert_eq!((store.reservations, store.copies), (1, 1));
    drop(worker);

    // Reopen with empty views and no notification channel. The checkpoint must
    // restore both the diagnostic and the deadline before the provider recovers.
    let views = ExportViews::default();
    let mut worker =
        ExportWorker::new(&profile.0, Some(&profile.0), views.clone(), &shutdown, &now);
    time.set(101);
    worker.poll(&mut store, &tasks);
    assert_eq!(workbench(&views), pending);
    assert_eq!(store.kept, [FIRST_URI]);
    assert_eq!(store.probes, [FIRST_URI]);
    time.set(102);
    worker.poll(&mut store, &tasks);
    let published = workbench(&views);
    for part in ["已发布", FIRST_URI, "name (2).txt", "Download/MioCube/"] {
        assert!(published.contains(part), "{published}");
    }
    assert!(!published.contains("name.txt") && !published.contains("等待确认"));
    assert_eq!(std::fs::read(private).unwrap(), CONTENT);
    assert_eq!(store.public.len(), 1);
    assert_eq!(store.public[FIRST_URI], CONTENT);
    assert_eq!(store.probes, [FIRST_URI, FIRST_URI]);
    assert_eq!((store.reservations, store.copies), (1, 1));
    assert!(store.cleanups.is_empty());
}

#[test]
fn android_download_restart_quarantines_only_the_damaged_publication() {
    use crate::android_bridge::downloads::{
        self, DownloadExportState, ExportViews, ExportWorker, PreparationError,
        tests::{CONTENT, FIRST_URI, Profile, ScriptedStore},
    };
    use std::{fs, sync::atomic::AtomicBool};

    for unreadable in [false, true] {
        let profile = Profile::new();
        let tasks = [profile.task("a"), profile.task("b"), profile.task("c")];
        let mut store = ScriptedStore::default();
        let shutdown = AtomicBool::new(false);
        let time = std::cell::Cell::new(100);
        let now = || time.get();
        let mut worker = ExportWorker::new(
            &profile.0,
            Some(&profile.0),
            ExportViews::default(),
            &shutdown,
            &now,
        );
        worker.poll(&mut store, &tasks[..2]);
        assert_eq!(store.reserve_calls, ["a", "b"]);
        let b_uri = store.probes[1].clone();
        assert_eq!(store.public[FIRST_URI], CONTENT);
        assert_eq!(store.public[&b_uri], CONTENT);

        // A failed copy owns a known abandoned reservation. The bridge
        // cannot establish ownership of an untracked row from its URI.
        store.cleanup_unavailable = true;
        store.copy_error = Some(PreparationError::PermanentError("copy failed".into()));
        worker.poll(&mut store, &[profile.task("abandoned")]);
        drop(worker);
        let orphan = store.cleanups.pop().unwrap();
        assert!(store.pending.contains_key(&orphan));
        store.cleanup_unavailable = false;
        let ambiguous = "content://media/external_primary/downloads/99";
        store.pending.insert(ambiguous.into(), vec![7]);
        store.reserve_calls.clear();

        let checkpoint = profile.checkpoint("a");
        if unreadable {
            fs::rename(&checkpoint, checkpoint.with_extension("saved")).unwrap();
            fs::create_dir(&checkpoint).unwrap();
        } else {
            fs::write(&checkpoint, b"{").unwrap();
        }
        let views = ExportViews::default();
        let mut worker =
            ExportWorker::new(&profile.0, Some(&profile.0), views.clone(), &shutdown, &now);
        for tick in [101, 102, 200] {
            time.set(tick);
            worker.poll(&mut store, &tasks);
        }
        assert_eq!(store.reserve_calls, ["c"]);
        assert_eq!(store.probes.len(), 3);
        assert_eq!(store.public.len(), 3);
        assert_eq!(store.public[FIRST_URI], CONTENT);
        assert_eq!(store.public[&b_uri], CONTENT);
        assert_eq!(store.public[&store.probes[2]], CONTENT);
        assert_eq!(store.cleanups, std::slice::from_ref(&orphan));
        assert!(!store.pending.contains_key(&orphan));
        assert_eq!(store.pending[ambiguous], [7]);

        let snapshot = Snapshot {
            downloads_export: downloads::snapshot(&views, &tasks),
            ..Snapshot::default()
        };
        assert!(matches!(
            &snapshot.downloads_export["a"],
            DownloadExportState::PublicationUnknown { last_confirmed_uri: Some(uri) }
                if uri == FIRST_URI
        ));
        let a = shares::android_download_text(&tasks[0], &snapshot).unwrap();
        for part in [
            "发布状态未知",
            "不会自动重新导出",
            "上次确认",
            FIRST_URI,
            "应用私有收件",
        ] {
            assert!(a.contains(part), "{a}");
        }
        assert!(!a.contains("已发布") && !a.contains("等待导出"), "{a}");
        for (task, uri) in [(&tasks[1], &b_uri), (&tasks[2], &store.probes[2])] {
            let text = shares::android_download_text(task, &snapshot).unwrap();
            assert!(
                text.contains("已发布到下载目录") && text.contains(uri),
                "{text}"
            );
        }
        for task in &tasks {
            assert_eq!(
                fs::read(task.saved_receive_path().unwrap()).unwrap(),
                CONTENT
            );
        }
        if unreadable {
            assert!(checkpoint.is_dir());
        } else {
            assert_eq!(fs::read(checkpoint).unwrap().as_slice(), b"{");
        }
    }
}

#[test]
fn android_download_failures_report_the_worker_stage_and_cleanup() {
    use crate::android_bridge::downloads::{
        self, ExportViews, ExportWorker, PreparationError,
        tests::{FIRST_URI, Profile, Readback, ScriptedStore},
    };
    use std::sync::atomic::AtomicBool;

    for (stage, cleanup) in [
        ("读取源文件", false),
        ("预留下载位置", false),
        ("复制", true),
        ("发布", false),
    ] {
        let profile = Profile::new();
        let mut task = profile.task("transfer");
        let mut store = ScriptedStore::default();
        let views = ExportViews::default();
        let shutdown = AtomicBool::new(false);
        let time = std::cell::Cell::new(100);
        let now = || time.get();
        let mut worker =
            ExportWorker::new(&profile.0, Some(&profile.0), views.clone(), &shutdown, &now);
        let denied = PreparationError::PermanentError("provider rejected request".into());
        match stage {
            "读取源文件" => task.local_path = None,
            "预留下载位置" => store.reserve_error = Some(denied),
            "复制" => {
                store.copy_error = Some(PreparationError::Transient("provider busy".into()));
                worker.poll(&mut store, std::slice::from_ref(&task));
                let reserved = Snapshot {
                    downloads_export: views.lock().unwrap().clone(),
                    ..Snapshot::default()
                };
                let text = shares::android_download_text(&task, &reserved).unwrap();
                assert!(text.contains("已预留") && text.contains("provider busy"));
                assert!(!text.contains(FIRST_URI) && !text.contains("name.txt"));
                store.copy_error = Some(denied);
                time.set(102);
            }
            "发布" => store.replies.push_back(Readback::Missing),
            _ => unreachable!(),
        }
        let tasks = [task];
        worker.poll(&mut store, &tasks);
        let snapshot = Snapshot {
            downloads_export: downloads::snapshot(&views, &tasks),
            ..Snapshot::default()
        };
        let text = shares::android_download_text(&tasks[0], &snapshot).unwrap();
        assert!(text.contains("导出失败") && text.contains(stage), "{text}");
        if matches!(stage, "预留下载位置" | "复制") {
            assert!(text.contains("provider rejected request"));
        }
        assert!(text.contains(if cleanup {
            "已尝试清理"
        } else {
            "未尝试清理"
        }));
        assert!(!text.contains(FIRST_URI));
        assert_eq!(!store.cleanups.is_empty(), cleanup);
    }
}

#[test]
fn android_guest_inbound_prompt_uses_the_waiting_task_id() {
    let incoming = make_file_task(
        "guest-transfer-22",
        "receive",
        "guest-device",
        "report.txt",
        false,
        FileState::AwaitingApproval,
        0,
        27,
        None,
        None,
    );
    let outgoing = make_file_task(
        "wrong-direction",
        "send",
        "guest-device",
        "report.txt",
        false,
        FileState::AwaitingApproval,
        0,
        27,
        None,
        None,
    );
    let files = shares::Snapshot::for_test(
        true,
        vec![],
        vec![],
        vec![incoming, outgoing],
        Default::default(),
    );
    let offer = files
        .inbound_offer()
        .expect("guest file awaiting a per-transfer decision");
    assert_eq!(offer.task_id, "guest-transfer-22");
    let approve = devices_v3::inbound_decision(&offer, true);
    let reject = devices_v3::inbound_decision(&offer, false);
    assert!(
        matches!(approve, Action::Files(shares::Action::Decide { task, approve: true }) if task == offer.task_id)
    );
    assert!(
        matches!(reject, Action::Files(shares::Action::Decide { task, approve: false }) if task == offer.task_id)
    );
}

#[test]
fn android_export_error_keeps_the_actionable_diagnosis() {
    let error = recovery_v3::android_export_failure(
        "保存文档与原恢复卡内容不一致。文档为空、损坏或不完整，不可用作恢复卡备份；请手动删除：content://example/document/1",
    );
    assert!(error.contains("内容不一致"));
    assert!(error.contains("请勿使用未完成的文档恢复私有网"));
    assert!(error.contains("请手动删除"));
}

#[test]
fn guest_diagnosis_uses_host_codes_and_preserves_compensation_details() {
    use miocube_types::host_ipc::LocalApiErrorCode as Code;

    assert_eq!(
        network_v3::guest_error_message(Code::PermissionDenied),
        Some("无权管理访客邀请，请检查本机权限和服务的访客共享规则。"),
    );
    assert_eq!(
        network_v3::guest_error_message(Code::InvalidArgument),
        Some("访客邀请参数无效，请检查备注、服务和有效期。"),
    );
    assert_eq!(
        network_v3::guest_error_message(Code::NotFound),
        Some("找不到这份访客邀请，请刷新访客列表。"),
    );
    assert_eq!(network_v3::guest_error_message(Code::Internal), None);
    assert_eq!(
        network_v3::guest_error_message(Code::SavedApplyPending),
        None
    );
}

thread_local! {
    static BACK_UPDATES: std::cell::RefCell<Vec<(i32, bool)>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[derive(Clone, PartialEq, Props)]
struct BackFixture {
    view_id: i32,
    recovery: bool,
}

#[component]
fn BackWorkbench(props: BackFixture) -> impl IntoElement {
    let ui = product_ui();
    if props.recovery {
        ui.open_network(NetworkTab::Recovery);
    }
    ui.mount_back_navigation(props.view_id, |id, available| {
        BACK_UPDATES.with_borrow_mut(|updates| updates.push((id, available)));
    });
    view()
        .flex_1()
        .flex_col()
        .child(control("打开邀请链接", move || {
            ui.load_link("miocube://invite/example")
        }))
        .child(control("打开设备文件", move || {
            let peer = ui.state.with_untracked(|s| s.devices[1].id.clone());
            ui.open_files(Some(peer));
        }))
        .child(control("打开网络页", move || ui.navigate(Route::Network)))
        .child(control("打开设置页", move || ui.navigate(Route::Settings)))
        .child(ui.screen_region())
}

fn mount_back_workbench(view_id: i32, recovery: bool) -> (Core<ApproxTextEngine>, Vec<MountItem>) {
    let mut core = Core::new(ApproxTextEngine, Size::new(Points(1080.), Points(920.)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::new::<BackWorkbench>(move || BackFixture {
        view_id,
        recovery,
    }));
    let items = core.commit().unwrap().items;
    (core, items)
}

fn assert_back_registration(core: &Core<ApproxTextEngine>, view_id: i32, available: bool) {
    assert_eq!(
        core.listens(nsh_core::ROOT_ID, EventKind::BackPress),
        available
    );
    BACK_UPDATES.with(|updates| assert_eq!(updates.take(), [(view_id, available)]));
}

fn commit_back(core: &mut Core<ApproxTextEngine>) -> Vec<MountItem> {
    assert!(core.listens(nsh_core::ROOT_ID, EventKind::BackPress));
    assert!(core.component_event(nsh_core::ROOT_ID, EventKind::BackPress, &EventPayload::None));
    core.commit().expect("Back changed the mounted UI").items
}

#[test]
fn android_back_keeps_detail_registered_until_the_second_commit() {
    let (mut core, home) = mount_back_workbench(1, false);
    assert_back_registration(&core, 1, false);
    let detail = press(&mut core, find_press_node(&home, "打开设备文件"));
    let detail_back = find_press_node(&detail, "← 返回全部设备");
    assert_back_registration(&core, 1, true);
    let overlay = press(&mut core, find_press_node(&home, "打开邀请链接"));
    let recovery = find_press_node(&overlay, "安全与恢复");
    BACK_UPDATES.with(|updates| assert!(updates.borrow().is_empty()));

    let closed = commit_back(&mut core);
    assert!(closed.iter().any(|item| matches!(
        item, MountItem::Delete { id } if *id == recovery
    )));
    assert!(!closed.iter().any(|item| matches!(
        item, MountItem::Delete { id } if *id == detail_back
    )));
    BACK_UPDATES.with(|updates| assert!(updates.borrow().is_empty()));
    let devices = commit_back(&mut core);
    find_press_node(&devices, "编排 ›");
    assert_back_registration(&core, 1, false);
}

#[test]
fn android_back_resyncs_each_recreated_view_and_returns_to_members() {
    let (mut core, home) = mount_back_workbench(1, false);
    let network = press(&mut core, find_press_node(&home, "打开网络页"));
    assert_back_registration(&core, 1, false);
    let recovery = press(&mut core, find_press_node(&network, "安全与恢复"));
    assert!(recovery.iter().any(|item| matches!(
        item, MountItem::Text { text, .. } if text.text == "备份与恢复"
    )));
    assert_back_registration(&core, 1, true);
    drop(core);

    // A replacement view needs its own initial notification even if the
    // previous view requested exactly the same registration.
    let (mut recreated, _) = mount_back_workbench(2, true);
    assert_back_registration(&recreated, 2, true);
    let members = commit_back(&mut recreated);
    assert!(members.iter().any(|item| matches!(
        item, MountItem::Text { text, .. } if text.text == "成员设备"
    )));
    assert_back_registration(&recreated, 2, false);
    drop(recreated);
    let (root, _) = mount_back_workbench(3, false);
    assert_back_registration(&root, 3, false);
}

#[test]
fn android_back_unregisters_at_each_subpage_parent() {
    let (mut core, home) = mount_back_workbench(1, false);
    let mut settings = press(&mut core, find_press_node(&home, "打开设置页"));
    assert_back_registration(&core, 1, false);
    for label in ["诊断与身份", "链路与测速"] {
        press(&mut core, find_press_node(&settings, label));
        assert_back_registration(&core, 1, true);
        settings = commit_back(&mut core);
        find_press_node(&settings, "诊断与身份");
        assert_back_registration(&core, 1, false);
    }
    press(&mut core, find_press_node(&home, "打开设备文件"));
    assert_back_registration(&core, 1, true);
    let devices = commit_back(&mut core);
    find_press_node(&devices, "编排 ›");
    assert_back_registration(&core, 1, false);
    press(&mut core, find_accessible_view(&home, "设置"));
    assert_back_registration(&core, 1, true);
    let _closed = commit_back(&mut core);
    assert_back_registration(&core, 1, false);
}

#[test]
fn compact_android_controls_keep_touch_size() {
    assert!(ui_kit::compact_android(true, 411.0));
    assert!(!ui_kit::compact_android(false, 411.0));
    assert!(!ui_kit::compact_android(true, 600.0));
    for desktop in [0.0, 24.0, 25.0, 27.0, 29.0, 34.0, 48.0, 54.0] {
        assert_eq!(ui_kit::touch_height(false, desktop), desktop);
        assert!(ui_kit::touch_height(true, desktop) >= 48.0);
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod notification_ui {
    use super::*;
    use crate::notifications_v3::{Drawer, Feed, Key, destination, outcome_text, permitted};
    use miocube_types::{
        NodeId,
        desktop_stream::ViewerInputIntent,
        notifications::{
            NotificationAction as CardAction, NotificationActionDto, NotificationActionKind,
            NotificationActionOutcomeDto as Outcome, NotificationCardDto,
            NotificationClickTarget as Target, NotificationCounter as Counter,
            NotificationFeedItemDto, NotificationHostCommand as Command,
            NotificationHostEvent as Event, NotificationId as Id, NotificationIntent as Intent,
            NotificationPreviewPolicy as Preview,
        },
    };

    const USER: Counter = Counter(3);
    const KEY: Key = (
        NodeId::from_bytes([1; 32]),
        Id([2; 16]),
        Id([3; 16]),
        Counter(1),
    );
    const REPLY: Id = Id([4; 16]);
    const DISMISS: Id = Id([5; 16]);

    fn show() -> Command {
        Command::Show {
            user_session: USER,
            popup: false,
            sound_enabled: true,
            item: NotificationFeedItemDto {
                origin_device_id: KEY.0,
                epoch: KEY.1,
                remaining_ms: 300_000,
                action_remaining_ms: 60_000,
                card: NotificationCardDto {
                    item_id: KEY.2,
                    revision: KEY.3,
                    app_name: "测试信箱".into(),
                    title: Some("午餐".into()),
                    preview: Some("周五见".into()),
                    actions: vec![
                        NotificationActionDto {
                            action_id: REPLY,
                            kind: NotificationActionKind::Reply,
                        },
                        NotificationActionDto {
                            action_id: DISMISS,
                            kind: NotificationActionKind::Dismiss,
                        },
                    ],
                },
            },
        }
    }

    fn drawer() -> Drawer {
        let mut d = Drawer::default();
        d.reset(Some(USER));
        d.apply(show(), 0);
        d.apply(show(), 1);
        assert_eq!(d.len(), 1);
        d
    }

    #[test]
    fn hide_is_local_but_dismiss_waits_for_withdrawal_and_correlated_result() {
        let mut d = drawer();
        let Command::Show { mut item, .. } = show() else {
            unreachable!()
        };
        item.card.revision = Counter(KEY.3.0 + 1);
        d.apply(
            Command::Show {
                user_session: USER,
                popup: false,
                sound_enabled: true,
                item,
            },
            2,
        );
        assert!(d.intent(KEY, Intent::Click, 2).is_none());
        assert!(matches!(
            d.intent(KEY, Intent::HideLocal, 2),
            Some(Event::Intent {
                intent: Intent::HideLocal,
                user_session: USER,
                ..
            })
        ));
        d.apply(show(), 3);
        assert_eq!(d.len(), 0);
        let mut d = drawer();
        let intent = Intent::Act {
            action_id: DISMISS,
            action: CardAction::Dismiss,
        };
        assert!(matches!(
            d.intent(KEY, intent.clone(), 2),
            Some(Event::Intent {
                intent: Intent::Act {
                    action: CardAction::Dismiss,
                    action_id: DISMISS
                },
                ..
            })
        ));
        assert!(d.intent(KEY, intent, 3).is_none());
        assert_eq!(d.len(), 1);
        let request_id = Id([6; 16]);
        d.apply(
            Command::Pending {
                user_session: USER,
                origin_device_id: KEY.0,
                epoch: KEY.1,
                item_id: KEY.2,
                revision: KEY.3,
                request_id,
            },
            4,
        );
        d.apply(
            Command::Hide {
                user_session: USER,
                origin_device_id: KEY.0,
                epoch: KEY.1,
                item_id: KEY.2,
            },
            5,
        );
        assert_eq!(d.len(), 0);
        for outcome in [Outcome::ConfirmedRemoved, Outcome::Unknown] {
            d.apply(
                Command::Result {
                    user_session: USER,
                    origin_device_id: KEY.0,
                    epoch: KEY.1,
                    request_id,
                    outcome,
                },
                6,
            );
            assert_eq!(d.feedback, Some(outcome_text(Outcome::ConfirmedRemoved)));
        }
    }

    #[test]
    fn receipt_survives_card_retirement_but_not_a_new_session() {
        let mut d = drawer();
        let request_id = Id([6; 16]);
        let pending = || Command::Pending {
            user_session: USER,
            origin_device_id: KEY.0,
            epoch: KEY.1,
            item_id: KEY.2,
            revision: KEY.3,
            request_id,
        };
        let result = |outcome| Command::Result {
            user_session: USER,
            origin_device_id: KEY.0,
            epoch: KEY.1,
            request_id,
            outcome,
        };
        d.apply(pending(), 1);
        d.apply(result(Outcome::Unknown), 2);
        d.apply(
            Command::ClearScope {
                user_session: USER,
                origin_device_id: KEY.0,
                epoch: KEY.1,
            },
            3,
        );
        d.apply(result(Outcome::ConfirmedRemoved), 4);
        assert_eq!(d.len(), 0);
        assert_eq!(d.feedback, Some(outcome_text(Outcome::Unknown)));

        d.reset(Some(Counter(USER.0 + 1)));
        for old in [
            show(),
            pending(),
            result(Outcome::Dispatched),
            Command::Navigate {
                user_session: USER,
                target: Target::resolve(KEY.0, true),
            },
        ] {
            assert!(d.apply(old, 5).is_none());
        }
        assert_eq!(d.len(), 0);
        assert_eq!(d.feedback, None);
    }

    #[test]
    fn reply_retries_only_after_local_rejection_and_while_the_host_still_offers_it() {
        let reply = |text| Intent::Act {
            action_id: REPLY,
            action: CardAction::Reply { text },
        };
        let mut d = drawer();
        assert!(d.intent(KEY, reply(" ".into()), 1).is_none());
        assert!(d.intent(KEY, reply("好".repeat(342)), 1).is_none());
        d.submit_intent(KEY, reply("未入队".into()), 2, |_| false);
        assert!(d.feedback.unwrap().contains("未提交"));

        assert!(d.intent(KEY, reply("confirm".into()), 3).is_some());
        assert!(d.intent(KEY, reply("不能双击".into()), 3).is_none());
        let pending = |request_id| Command::Pending {
            user_session: USER,
            origin_device_id: KEY.0,
            epoch: KEY.1,
            item_id: KEY.2,
            revision: KEY.3,
            request_id,
        };
        let result = |request_id, outcome| Command::Result {
            user_session: USER,
            origin_device_id: KEY.0,
            epoch: KEY.1,
            request_id,
            outcome,
        };
        let refused = Id([6; 16]);
        d.apply_feed(
            Feed {
                session: USER,
                commands: vec![pending(refused), result(refused, Outcome::Denied)],
                items: None,
            },
            None,
            4,
        );
        assert_eq!(d.feedback, Some(outcome_text(Outcome::Denied)));

        assert!(
            matches!(d.intent(KEY, reply("好".into()), 6), Some(Event::Intent {
            intent: Intent::Act { action_id: REPLY, action: CardAction::Reply { text } }, ..
        }) if text == "好")
        );
        let accepted = Id([7; 16]);
        d.apply(pending(accepted), 7);
        let Command::Show { mut item, .. } = show() else {
            unreachable!()
        };
        assert!(item.card.revoke_reply());
        d.apply_feed(
            Feed {
                session: USER,
                commands: vec![result(accepted, Outcome::Denied)],
                items: Some(vec![item.clone()]),
            },
            None,
            8,
        );
        assert!(d.intent(KEY, reply("远端拒绝不能重开".into()), 9).is_none());
        d.apply(show(), 9);
        assert!(
            d.intent(KEY, reply("延迟同版卡片不能重开".into()), 9)
                .is_none()
        );
        assert!(
            d.intent(
                KEY,
                Intent::Act {
                    action_id: DISMISS,
                    action: CardAction::Dismiss
                },
                9
            )
            .is_some()
        );

        let mut d = drawer();
        let lost = Id([8; 16]);
        assert!(d.intent(KEY, reply("结果未知".into()), 10).is_some());
        d.apply(pending(lost), 11);
        d.apply(result(lost, Outcome::Unknown), 12);
        d.apply(show(), 13);
        assert!(d.intent(KEY, reply("不能重发".into()), 14).is_none());
        d.apply_feed(
            Feed {
                session: USER,
                commands: vec![],
                items: Some(vec![item]),
            },
            None,
            15,
        );
        assert!(d.intent(KEY, reply("不能重发".into()), 16).is_none());
        assert!(drawer().intent(KEY, reply("迟到".into()), 60_000).is_none());
        d.reset(Some(Counter(4)));
        d.apply(show(), 1);
        assert_eq!(d.len(), 0);
        assert!(d.intent(KEY, Intent::Click, 2).is_none());
        assert!(outcome_text(Outcome::Dispatched).contains("已发送"));
        assert!(outcome_text(Outcome::Unknown).contains("结果未知"));
        assert!(outcome_text(Outcome::Stale).contains("过期"));
    }

    #[test]
    fn same_revision_reply_revocation_leaves_dismissal_and_new_revision_can_reply() {
        let mut d = drawer();
        let Command::Show { mut item, .. } = show() else {
            unreachable!()
        };
        let original = item.clone();
        assert!(item.card.revoke_reply());
        d.apply_feed(
            Feed {
                session: USER,
                commands: vec![],
                items: Some(vec![item]),
            },
            None,
            2,
        );
        let reply = |action_id| Intent::Act {
            action_id,
            action: CardAction::Reply {
                text: "收到".into(),
            },
        };
        assert!(d.intent(KEY, reply(REPLY), 3).is_none());
        assert!(
            d.intent(
                KEY,
                Intent::Act {
                    action_id: DISMISS,
                    action: CardAction::Dismiss
                },
                3
            )
            .is_some()
        );
        let mut newer = original;
        newer.card.revision = Counter(KEY.3.0 + 1);
        let next_reply = Id([19; 16]);
        newer
            .card
            .actions
            .iter_mut()
            .find(|action| action.action_id == REPLY)
            .unwrap()
            .action_id = next_reply;
        let newer_key = (KEY.0, KEY.1, KEY.2, newer.card.revision);
        d.apply_feed(
            Feed {
                session: USER,
                commands: vec![],
                items: Some(vec![newer]),
            },
            None,
            4,
        );
        assert!(d.intent(newer_key, reply(next_reply), 5).is_some());
    }

    #[test]
    fn private_snapshot_replaces_a_full_recovery_set_and_obeys_the_session() {
        for count in [63, 64] {
            let mut d = drawer();
            let Command::Show { item, .. } = show() else {
                unreachable!()
            };
            let items = (0..count)
                .map(|i| {
                    let mut item = item.clone();
                    item.card.item_id = Id([i; 16]);
                    item.card.actions.clear();
                    item
                })
                .collect::<Vec<_>>();
            let clear = Command::ClearScope {
                user_session: USER,
                origin_device_id: KEY.0,
                epoch: KEY.1,
            };
            d.apply_feed(
                Feed {
                    session: USER,
                    commands: vec![clear],
                    items: Some(items.clone()),
                },
                None,
                2,
            );
            assert_eq!(d.len(), count as usize);
            d.apply_feed(
                Feed {
                    session: USER,
                    commands: vec![],
                    items: Some(vec![]),
                },
                None,
                3,
            );
            assert_eq!(d.len(), 0);
            d.reset(Some(Counter(USER.0 + 1)));
            assert!(
                d.apply_feed(
                    Feed {
                        session: USER,
                        commands: vec![],
                        items: Some(items)
                    },
                    None,
                    4
                )
                .is_none()
            );
            assert_eq!(d.len(), 0);
        }
    }

    fn member_snapshot() -> Snapshot {
        let peer = KEY.0;
        Snapshot {
            stage: Stage::Ready,
            devices: vec![node::Device {
                id: peer.to_string(),
                display_name: Some("手机".into()),
                own: false,
                administrator: false,
            }],
            host_features: Some(node::HostFeaturesSnapshot {
                remote_acl: Some(node::RemoteAclSnapshot {
                    subject: NodeId::from_bytes([0; 32]),
                    services: vec![node::RemoteAclServiceSummary {
                        provider: peer,
                        service: node::AclService::DesktopStream,
                        enabled: Some(true),
                        supported: Some(true),
                        allowed: true,
                        members_default_allow: false,
                        peer_rules: Default::default(),
                        saved_revision: None,
                    }],
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn click_obeys_the_host_target_and_rechecks_live_membership_and_stream_acl() {
        let mut d = drawer();
        let mut s = member_snapshot();
        assert!(matches!(
            d.intent(KEY, Intent::Click, 1),
            Some(Event::Intent {
                intent: Intent::Click,
                ..
            })
        ));
        for allowed in [true, false] {
            let target = d
                .apply(
                    Command::Navigate {
                        user_session: USER,
                        target: Target::resolve(KEY.0, allowed),
                    },
                    2,
                )
                .unwrap();
            let (device, intent) = destination(&s, target).unwrap();
            assert_eq!(device.id, KEY.0.to_string());
            assert_eq!(intent, allowed.then_some(ViewerInputIntent::ViewOnly));
        }

        let target = Target::resolve(KEY.0, true);
        let row = &mut s
            .host_features
            .as_mut()
            .unwrap()
            .remote_acl
            .as_mut()
            .unwrap()
            .services[0];
        row.allowed = false;
        assert_eq!(destination(&s, target.clone()).unwrap().1, None);
        let row = &mut s
            .host_features
            .as_mut()
            .unwrap()
            .remote_acl
            .as_mut()
            .unwrap()
            .services[0];
        row.allowed = true;
        row.supported = Some(false);
        assert_eq!(destination(&s, target.clone()).unwrap().1, None);
        s.host_features = None;
        let (device, intent) = destination(&s, target.clone()).unwrap();
        assert_eq!(device.id, KEY.0.to_string());
        assert_eq!(intent, None);
        s.devices.clear();
        assert!(destination(&s, target).is_none());
    }

    #[cfg(not(target_os = "android"))]
    #[test]
    fn desktop_click_only_dispatches_view_only_and_keeps_detail_as_fallback() {
        static WORKER: OnceLock<Worker> = OnceLock::new();
        #[component]
        fn ClickInbox() -> impl IntoElement {
            let (sender, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let worker = WORKER.get_or_init(|| Worker {
                sender,
                state: Default::default(),
                #[cfg(all(windows, feature = "host-runtime"))]
                active_client: Default::default(),
            });
            let ui = Ui::new(worker, member_snapshot());
            ui.overlay.set(Some(Overlay::Notifications));
            ui.follow_notification(Target::resolve(KEY.0, true));
            #[cfg(all(windows, feature = "host-runtime"))]
            assert!(matches!(
                rx.try_recv().unwrap().action,
                Action::DesktopStream(desktop_stream::Action::OpenViewOnly(peer)) if peer == KEY.0
            ));
            assert!(matches!(
                rx.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ));
            assert_eq!(ui.route.get_untracked(), Route::Device(KEY.0.to_string()));
            assert!(ui.overlay.get_untracked().is_none());

            let mut denied = member_snapshot();
            denied.host_features = None;
            ui.apply_snapshot(denied);
            ui.navigate(Route::Devices);
            ui.follow_notification(Target::resolve(KEY.0, true));
            assert_eq!(ui.route.get_untracked(), Route::Device(KEY.0.to_string()));
            assert!(matches!(
                rx.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ));
            view().child(text("设备详情"))
        }
        let mut core = Core::new(ApproxTextEngine, Size::new(Points(960.), Points(900.)));
        core.mount_root(&element::Root::of::<ClickInbox>());
        core.commit().unwrap();
    }

    #[test]
    fn windows_notification_never_reuses_an_active_window() {
        use crate::desktop_stream::should_open_viewer;

        assert_eq!(
            should_open_viewer(false, ViewerInputIntent::ViewOnly),
            Ok(true)
        );
        assert!(should_open_viewer(true, ViewerInputIntent::ViewOnly).is_err());
        assert_eq!(
            should_open_viewer(false, ViewerInputIntent::Interactive),
            Ok(true)
        );
        assert_eq!(
            should_open_viewer(true, ViewerInputIntent::Interactive),
            Ok(false)
        );
    }

    #[test]
    fn android_notification_keeps_full_preference_identity_for_same_name_peers() {
        let mut s = member_snapshot();
        let first = KEY.0;
        let second = NodeId::from_bytes([32; 32]);
        let mut same_name = s.devices[0].clone();
        same_name.id = second.to_string();
        s.devices.push(same_name);
        let acl = s
            .host_features
            .as_mut()
            .unwrap()
            .remote_acl
            .as_mut()
            .unwrap();
        let mut second_row = acl.services[0].clone();
        second_row.provider = second;
        acl.services.push(second_row);

        let preferences = BTreeMap::from([
            (first.to_string(), "DirectTouch"),
            (second.to_string(), "OnScreenTouchpad"),
        ]);
        for (peer, saved_mode) in [(first, "DirectTouch"), (second, "OnScreenTouchpad")] {
            let (device, intent) = destination(&s, Target::resolve(peer, true)).unwrap();
            assert_eq!(intent, Some(ViewerInputIntent::ViewOnly));
            assert_eq!(devices_v3::device_name(device), "手机");
            assert_eq!(device.id, peer.to_string());
            assert_eq!(preferences.get(&device.id), Some(&saved_mode));
        }
    }

    #[test]
    fn notification_grants_never_target_guests_self_or_a_departed_member() {
        let mut s = member_snapshot();
        let service = node::AclService::Notifications;
        let grant = Action::SetLocalServicePeerRule {
            service,
            peer: KEY.0,
            allowed: true,
        };
        assert!(permitted(&s, &grant));
        assert!(!permitted(
            &s,
            &Action::CreateGuest {
                alias: None,
                service,
                ttl_secs: 60
            }
        ));
        s.guest_mode = true;
        s.administrator = true;
        assert!(!permitted(&s, &grant));
        assert!(!permitted(
            &s,
            &Action::SetRemoteProviderPolicy {
                service,
                provider: KEY.0,
                target: node::RemotePolicyTarget::LocalHost,
                allowed: true,
                expected_revision: None,
            }
        ));
        s.guest_mode = false;
        s.devices[0].own = true;
        assert!(!permitted(&s, &grant));
        s.devices.clear();
        assert!(!permitted(&s, &grant));
    }

    #[test]
    fn preview_is_the_only_notification_preference_written_to_the_profile() {
        use crate::ui_preferences::UiPreferences;
        let profile = ui_preferences::tests::TestProfile::new();
        let store = profile.store();
        assert_eq!(store.load().notification_preview, Preview::WhenUnlocked);
        let mut prefs = UiPreferences::from_json(&serde_json::json!({
            "notification_preview": "invalid", "title": "午餐", "preview": "周五见",
            "app_blocklist": ["测试信箱"], "draft": "好",
        }));
        assert_eq!(prefs.notification_preview, Preview::WhenUnlocked);
        for policy in [Preview::Always, Preview::WhenUnlocked, Preview::Never] {
            prefs.notification_preview = policy;
            store.save(&prefs).unwrap();
            assert_eq!(store.load(), prefs);
            let json = prefs.to_json();
            assert_eq!(json["close_to_tray"], serde_json::json!(prefs.close_to_tray));
            assert_eq!(json["developer_debug"], serde_json::json!(false));
            assert_eq!(json["notification_preview"], serde_json::json!(policy));
            for forbidden in ["title", "preview", "app_blocklist", "draft"] {
                assert!(json.get(forbidden).is_none(), "secret leaked: {forbidden}");
            }
        }
    }

    #[test]
    fn notification_button_opens_a_drawer_without_a_fifth_destination() {
        #[component]
        fn Inbox() -> impl IntoElement {
            let ui = product_ui();
            ui.state.update(|s| s.devices[1].id = KEY.0.to_string());
            ui.notifications.drawer.set(drawer());
            ui.screen_region()
        }
        let mut core = Core::new(ApproxTextEngine, Size::new(Points(960.), Points(900.)));
        core.set_content_culling(false);
        core.mount_root(&element::Root::of::<Inbox>());
        let home = core.commit().unwrap().items;
        assert_primary_navigation(&home);
        let notif_sheet = press(&mut core, find_press_node(&home, "跨设备通知"));
        let recent = press(
            &mut core,
            find_press_node(&notif_sheet, "最近收到的通知（远端回复 / 清除）"),
        );
        let opened = press(&mut core, find_press_node(&recent, "处理通知 ›"));
        for label in ["仅在这里隐藏", "按名称隐藏", "在来源设备清除"] {
            find_press_node(&opened, label);
        }
        for expected in ["Remote", "测试信箱", "午餐", "周五见", "发送"] {
            assert!(
                opened
                    .iter()
                    .any(|item| matches!(item, MountItem::Text { text, .. }
                if text.text == expected))
            );
        }
        assert_no_developer_ui(&opened);
    }

    #[test]
    fn pause_tray_exit_and_network_loss_drop_the_drawer_before_host_ack() {
        static WORKER: OnceLock<Worker> = OnceLock::new();
        #[component]
        fn SuspendInbox() -> impl IntoElement {
            let (sender, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let worker = Worker {
                sender,
                state: Default::default(),
                #[cfg(all(windows, feature = "host-runtime"))]
                active_client: Default::default(),
            };
            let ui = Ui::new(WORKER.get_or_init(|| worker), member_snapshot());
            for reason in ["pause", "tray", "lock", "network"] {
                ui.notifications.suspended.set(false);
                ui.notifications.drawer.set(drawer());
                ui.overlay.set(Some(Overlay::Notifications));
                match reason {
                    "pause" => {
                        ui.send(Action::PauseNetwork);
                        assert!(matches!(
                            rx.try_recv().unwrap().action,
                            Action::PauseNetwork
                        ));
                    }
                    "tray" => ui.suspend_notifications(),
                    "lock" => {
                        let mut locked = member_snapshot();
                        locked.notifications.receive =
                            miocube_types::notifications::NotificationCapabilityState::Suspended;
                        ui.apply_snapshot(locked);
                    }
                    _ => ui.apply_snapshot(Snapshot {
                        stage: Stage::Down,
                        ..Default::default()
                    }),
                }
                assert_eq!(ui.notifications.drawer.get_untracked().len(), 0);
                assert!(ui.overlay.get_untracked().is_none());
            }
            view().child(text("已暂停"))
        }
        let mut core = Core::new(ApproxTextEngine, Size::new(Points(960.), Points(900.)));
        core.mount_root(&element::Root::of::<SuspendInbox>());
        core.commit().unwrap();
    }
}

#[test]
fn continuity_lens_switcher_stays_hidden_by_default_and_grows_on_demand() {
    #[component]
    fn ContinuityWorkbench() -> impl IntoElement {
        let ui = product_ui();
        ui.screen_region()
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(1240.), Points(780.)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<ContinuityWorkbench>());
    let home = core.commit().unwrap().items;
    assert_primary_navigation(&home);
    assert!(
        find_all_press_nodes(&home, "开发").is_empty(),
        "Dev lens should stay hidden when disabled"
    );
    assert!(
        find_all_press_nodes(&home, "私网").is_empty(),
        "Mesh lens should stay hidden when disabled"
    );

    let settings = press(&mut core, find_accessible_view(&home, "设置"));
    let advanced = press(&mut core, find_accessible_view(&settings, "进阶能力与调试"));
    let close_btn = find_accessible_view(&advanced, "关闭");
    let dev_toggle = find_accessible_view(&advanced, "远程开发");
    let mesh_toggle = find_accessible_view(&advanced, "虚拟私网");
    let after_dev = press(&mut core, dev_toggle);
    find_press_node(&after_dev, "开发");
    assert!(
        find_all_press_nodes(&after_dev, "私网").is_empty(),
        "Mesh lens still hidden before opt-in"
    );
    let after_mesh = press(&mut core, mesh_toggle);
    let dev_btn = find_press_node(&after_mesh, "开发");
    let mesh_btn = find_press_node(&after_mesh, "私网");
    press(&mut core, close_btn);

    let dev_page = press(&mut core, dev_btn);
    assert!(dev_page.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text == "远程开发"
    )));
    let mesh_page = press(&mut core, mesh_btn);
    assert!(mesh_page.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text == "私网设备"
    )));
}

#[test]
fn terminal_launch_formats_real_miocube_ssh_command() {
    assert_eq!(
        crate::terminal_launch::ssh_command_string("u22sz", None),
        "miocube ssh u22sz"
    );
    assert_eq!(
        crate::terminal_launch::ssh_command_string("u22sz", Some("dev-build")),
        "miocube ssh u22sz --workspace dev-build"
    );
    assert_eq!(
        crate::terminal_launch::ssh_command_string("my host", Some("api v2")),
        "miocube ssh \"my host\" --workspace \"api v2\""
    );
}

#[test]
fn subtractive_acl_peer_allowed_respects_members_default_allow() {
    let peer_a: miocube_types::NodeId =
        "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c"
            .parse()
            .unwrap();
    let peer_b: miocube_types::NodeId =
        "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"
            .parse()
            .unwrap();

    let mut rules = BTreeMap::new();
    rules.insert(peer_a, false);
    assert!(!settings_sheet_v4::acl_peer_allowed(true, &rules, &peer_a));
    assert!(settings_sheet_v4::acl_peer_allowed(true, &rules, &peer_b));
    assert!(!settings_sheet_v4::acl_peer_allowed(false, &rules, &peer_a));
    assert!(!settings_sheet_v4::acl_peer_allowed(false, &rules, &peer_b));

    rules.insert(peer_b, true);
    assert!(settings_sheet_v4::acl_peer_allowed(true, &rules, &peer_b));
    assert!(settings_sheet_v4::acl_peer_allowed(false, &rules, &peer_b));
}

#[test]
fn desktop_stream_playback_issue_emits_chinese_toast_once_per_timestamp() {
    use miocube_types::desktop_stream::{StreamIssue, ViewerStatus};
    use std::time::Instant;

    for (issue, expected) in [
        (StreamIssue::Busy, "已有其他观看者"),
        (StreamIssue::Hardware, "硬件路径不可用"),
        (StreamIssue::Denied, "未获授权"),
        (StreamIssue::NoDisplay, "没有可用的活动显示器"),
        (StreamIssue::HostFailed, "采集或远控失败"),
        (StreamIssue::InvalidMedia, "关键帧无效"),
        (StreamIssue::Interrupted, "中断或超时"),
        (StreamIssue::Connection, "无法连接"),
        (StreamIssue::Window, "观看窗口"),
    ] {
        let msg = stream_issue_toast_message(issue);
        assert!(msg.contains(expected), "{issue:?} => {msg}");
    }

    #[component]
    fn StreamToastHarness() -> impl IntoElement {
        let ui = product_ui();
        let t1 = Instant::now();
        let t2 = t1 + Duration::from_millis(5);

        let mut snap1 = ui.state.get_untracked();
        snap1.desktop_stream.set_test_playback(ViewerStatus {
            last_issue: Some(StreamIssue::Busy),
            last_issue_at: Some(t1),
            ..Default::default()
        });
        ui.apply_snapshot(snap1.clone());
        let first = ui.toast_message.get_untracked().expect("first stream toast");
        assert!(first.contains("已有其他观看者"), "{first}");

        // Dismissing toast and receiving another snapshot with the same timestamp must not re-toast.
        ui.toast_message.set(None);
        snap1.message = "poll".into();
        ui.apply_snapshot(snap1);
        assert!(ui.toast_message.get_untracked().is_none());

        // A newer failure timestamp triggers a fresh toast immediately.
        let mut snap2 = ui.state.get_untracked();
        snap2.desktop_stream.set_test_playback(ViewerStatus {
            last_issue: Some(StreamIssue::NoDisplay),
            last_issue_at: Some(t2),
            ..Default::default()
        });
        ui.apply_snapshot(snap2);
        let second = ui.toast_message.get_untracked().expect("second stream toast");
        assert!(second.contains("没有可用的活动显示器"), "{second}");

        ui.screen_region()
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(960.), Points(720.)));
    core.mount_root(&element::Root::of::<StreamToastHarness>());
    let mounted = core.commit().unwrap();
    assert!(mounted.items.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text.contains("没有可用的活动显示器")
    )));
}

#[test]
fn ordinary_daily_mode_hides_dev_and_mesh_leaks_and_opens_remote_desktop_sheet() {
    #[component]
    fn OrdinaryWorkbench() -> impl IntoElement {
        let ui = product_ui();
        ui.state.update(|s| {
            if let Some(acl) = s
                .host_features
                .as_mut()
                .and_then(|f| f.local_acl.as_mut())
            {
                acl.services.push(node::AclServiceSummary {
                    service: node::AclService::Terminal,
                    enabled: true,
                    supported: true,
                    active: None,
                    members_default_allow: false,
                    peer_rules: BTreeMap::new(),
                });
            }
        });
        ui.screen_region()
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(1120.), Points(860.)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<OrdinaryWorkbench>());
    let home = core.commit().unwrap().items;

    // 1. Clicking Remote Desktop tile opens dedicated RemoteDesktopOpts sheet (not Settings).
    let rd = press(&mut core, find_press_node(&home, "远程桌面"));
    assert!(rd.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text == "远程桌面选项"
    )));
    find_accessible_view(&rd, "启用远程桌面");
    find_accessible_view(&rd, "别人看我桌面时自动静音本机扬声器");
    press(&mut core, find_accessible_view(&rd, "关闭"));

    // 2. Settings root is slimmed to 3 rows (no duplicate local services or file folder row) and omits P2P Relay / genesis wording.
    let settings = press(&mut core, find_accessible_view(&home, "设置"));
    assert!(settings.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text == "本机名称"
    )));
    assert!(settings.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text == "安全、备份与退出网络"
    )));
    assert!(!settings.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. }
            if text.text == "本机共享与权限"
                || text.text == "文件保存位置"
                || text.text.contains("P2P 中继服务器")
                || text.text.contains("持有创世凭证")
    )));
    let advanced = press(&mut core, find_accessible_view(&settings, "进阶能力与调试"));
    assert!(!advanced.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text == "开发与私网本机服务权限"
    )));
    press(&mut core, find_accessible_view(&advanced, "关闭"));

    // 3. Device sheet hides Dev & Mesh leaks when both lenses are off while keeping governance untouched.
    let expanded = press(&mut core, find_press_node(&home, "当前离线 (1 台) · Remote"));
    let peer = press(&mut core, find_accessible_view(&expanded, "单机选项"));
    assert!(!peer.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. }
            if text.text.contains("复制 VIP")
                || text.text.contains("开发服务与私网")
                || text.text == "远程终端"
                || text.text == "端口转发"
                || text.text.contains("对端虚拟私网 IP")
    )));
    find_press_node(&peer, "高级权限与成员治理");
    press(&mut core, find_accessible_view(&peer, "关闭"));

    // 4. Status popover omits dangerous Stop/Restart background service buttons while healthy.
    let status = press(&mut core, find_accessible_view(&home, "状态与快捷控制"));
    assert!(!status.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text == "停止服务" || text.text == "重启服务"
    )));
    let diag = press(&mut core, find_accessible_view(&status, "连接体检"));
    let diag_expanded = press(&mut core, find_accessible_view(&diag, "技术参数"));
    let relay_from_diag = press(&mut core, find_accessible_view(&diag_expanded, "P2P 中继服务器"));
    let back_to_diag = press(&mut core, find_accessible_view(&relay_from_diag, "返回 连接体检"));
    assert!(back_to_diag.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text == "连接体检与自诊断"
    )));
    press(&mut core, find_accessible_view(&back_to_diag, "关闭"));

    // 5. Add-device MoreInvites guest options do not leak Dev services when dev_lens_enabled is false.
    let add = press(&mut core, find_accessible_view(&home, "添加设备"));
    let more = press(&mut core, find_accessible_view(&add, "入网码与临时访客管理"));
    assert!(!more.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text.contains("端口转发") || text.text == "终端"
    )));
}

#[test]
fn dev_only_and_mesh_only_lenses_reveal_only_their_own_sections() {
    #[component]
    fn DevOnlyWorkbench() -> impl IntoElement {
        let ui = product_ui();
        ui.state.update(|s| {
            if let Some(acl) = s
                .host_features
                .as_mut()
                .and_then(|f| f.local_acl.as_mut())
            {
                acl.services.push(node::AclServiceSummary {
                    service: node::AclService::Terminal,
                    enabled: true,
                    supported: true,
                    active: None,
                    members_default_allow: false,
                    peer_rules: BTreeMap::new(),
                });
            }
        });
        ui.set_dev_lens_enabled(true);
        ui.screen_region()
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(1120.), Points(860.)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<DevOnlyWorkbench>());
    let home = core.commit().unwrap().items;
    let settings = press(&mut core, find_accessible_view(&home, "设置"));
    let advanced = press(&mut core, find_accessible_view(&settings, "进阶能力与调试"));
    let services = press(&mut core, find_accessible_view(&advanced, "开发与私网本机服务权限"));
    assert!(services.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text == "远程开发服务"
    )));
    assert!(!services.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text == "日常协作服务" || text.text.contains("虚拟私网入站")
    )));
    press(&mut core, find_accessible_view(&services, "关闭"));
    let expanded = press(&mut core, find_press_node(&home, "当前离线 (1 台) · Remote"));
    let peer = press(&mut core, find_accessible_view(&expanded, "单机选项"));
    let inbound = press(&mut core, find_press_node(&peer, "允许「Remote」访问本机"));
    assert!(inbound.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text == "远程开发访问"
    )));
    assert!(!inbound.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text.contains("对端虚拟私网 IP")
    )));

    #[component]
    fn MeshOnlyWorkbench() -> impl IntoElement {
        let ui = product_ui();
        ui.set_mesh_lens_enabled(true);
        ui.screen_region()
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(1120.), Points(860.)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<MeshOnlyWorkbench>());
    let home = core.commit().unwrap().items;
    let settings = press(&mut core, find_accessible_view(&home, "设置"));
    let advanced = press(&mut core, find_accessible_view(&settings, "进阶能力与调试"));
    let services = press(&mut core, find_accessible_view(&advanced, "开发与私网本机服务权限"));
    assert!(!services.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text == "日常协作服务" || text.text == "远程开发服务"
    )));
    assert!(services.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text.contains("虚拟私网入站")
    )));
    press(&mut core, find_accessible_view(&services, "关闭"));
    let expanded = press(&mut core, find_press_node(&home, "当前离线 (1 台) · Remote"));
    let peer = press(&mut core, find_accessible_view(&expanded, "单机选项"));
    let inbound = press(&mut core, find_press_node(&peer, "允许「Remote」访问本机"));
    assert!(inbound.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text == "私网 IP 访问"
    )));
    assert!(!peer.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text == "远程终端" || text.text == "端口转发"
    )));
}

#[test]
fn enabling_dev_or_mesh_lens_reveals_matching_settings_and_device_sheet_sections() {
    #[component]
    fn LensSwitchWorkbench() -> impl IntoElement {
        let ui = product_ui();
        ui.state.update(|s| {
            if let Some(acl) = s
                .host_features
                .as_mut()
                .and_then(|f| f.local_acl.as_mut())
            {
                acl.services.push(node::AclServiceSummary {
                    service: node::AclService::Terminal,
                    enabled: true,
                    supported: true,
                    active: None,
                    members_default_allow: false,
                    peer_rules: BTreeMap::new(),
                });
            }
        });
        ui.set_dev_lens_enabled(true);
        ui.set_mesh_lens_enabled(true);
        ui.screen_region()
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(1120.), Points(860.)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<LensSwitchWorkbench>());
    let home = core.commit().unwrap().items;

    let settings = press(&mut core, find_accessible_view(&home, "设置"));
    let advanced = press(&mut core, find_accessible_view(&settings, "进阶能力与调试"));
    let services = press(&mut core, find_accessible_view(&advanced, "开发与私网本机服务权限"));
    assert!(services.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text == "远程开发服务"
    )));
    assert!(services.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text.contains("虚拟私网入站")
    )));
    press(&mut core, find_accessible_view(&services, "关闭"));

    let expanded = press(&mut core, find_press_node(&home, "当前离线 (1 台) · Remote"));
    let peer = press(&mut core, find_accessible_view(&expanded, "单机选项"));
    let inbound = press(&mut core, find_press_node(&peer, "允许「Remote」访问本机"));
    assert!(inbound.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text == "开发服务与私网 IP 访问"
    )));
    let dev_mesh = press(
        &mut core,
        find_accessible_view(&inbound, "开发服务与私网 IP 访问"),
    );
    assert!(dev_mesh.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text == "远程终端"
    )));
    assert!(dev_mesh.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text.contains("端口转发")
    )));
}

#[test]
fn daily_grid_columns_and_density_hysteresis_match_spec() {
    use crate::daily_lens_v4::{daily_grid_columns, next_compact_density};

    // Ultra-wide >= 1320
    assert_eq!(daily_grid_columns(1400.0, 5), 5);
    assert_eq!(daily_grid_columns(1400.0, 4), 4);
    assert_eq!(daily_grid_columns(1400.0, 3), 3);
    assert_eq!(daily_grid_columns(1400.0, 2), 2);
    assert_eq!(daily_grid_columns(1400.0, 1), 1);

    // Standard 900..1320
    assert_eq!(daily_grid_columns(1120.0, 5), 3);
    assert_eq!(daily_grid_columns(1120.0, 4), 4);
    assert_eq!(daily_grid_columns(1120.0, 3), 3);
    assert_eq!(daily_grid_columns(1120.0, 2), 2);
    assert_eq!(daily_grid_columns(1120.0, 1), 1);

    // Mid-narrow 760..900
    assert_eq!(daily_grid_columns(820.0, 5), 3);
    assert_eq!(daily_grid_columns(820.0, 4), 2);
    assert_eq!(daily_grid_columns(820.0, 3), 3);
    assert_eq!(daily_grid_columns(820.0, 2), 2);

    // Narrow 560..760
    assert_eq!(daily_grid_columns(680.0, 5), 2);
    assert_eq!(daily_grid_columns(680.0, 4), 2);
    assert_eq!(daily_grid_columns(680.0, 3), 2);
    assert_eq!(daily_grid_columns(680.0, 2), 2);
    assert_eq!(daily_grid_columns(680.0, 1), 1);

    // Mobile < 560
    for n in 0..=5 {
        assert_eq!(daily_grid_columns(390.0, n), 1);
    }

    // Desktop height hysteresis: <740 compact, >=760 spacious, 740..760 holds previous
    assert!(next_compact_density(1120.0, 739.0, false));
    assert!(next_compact_density(1120.0, 750.0, true));
    assert!(!next_compact_density(1120.0, 750.0, false));
    assert!(!next_compact_density(1120.0, 760.0, true));

    // Mobile (<560) locks compact regardless of height (immune to soft keyboard resize)
    assert!(next_compact_density(390.0, 900.0, false));
    assert!(next_compact_density(390.0, 420.0, false));
}

#[test]
fn daily_five_cards_hide_undo_recall_and_zero_ghost_invariants() {
    #[component]
    fn FiveCardsWorkbench() -> impl IntoElement {
        let ui = product_ui();
        ui.state.update(|s| {
            if let Some(acl) = s
                .host_features
                .as_mut()
                .and_then(|f| f.local_acl.as_mut())
            {
                for row in &mut acl.services {
                    if row.service == node::AclService::Files {
                        row.enabled = false;
                    }
                }
            }
            s.files = shares::Snapshot::for_test(false, vec![], vec![], vec![], Default::default());
        });
        view()
            .flex_col()
            .flex_1()
            .min_h(px(0.0))
            .child(ui.screen_region())
            .child(
                view()
                    .accessible(true)
                    .label("__test_external_enable_files")
                    .on_press(move || {
                        let mut external = ui.state.get_untracked();
                        if let Some(acl) = external
                            .host_features
                            .as_mut()
                            .and_then(|f| f.local_acl.as_mut())
                        {
                            for row in &mut acl.services {
                                if row.service == node::AclService::Files {
                                    row.enabled = true;
                                }
                            }
                        }
                        ui.apply_snapshot(external);
                    }),
            )
            .child(
                view()
                    .accessible(true)
                    .label("__test_hide_all_five")
                    .on_press(move || {
                        let mut all_off = ui.state.get_untracked();
                        if let Some(acl) = all_off
                            .host_features
                            .as_mut()
                            .and_then(|f| f.local_acl.as_mut())
                        {
                            for row in &mut acl.services {
                                row.enabled = false;
                            }
                        }
                        all_off.clipboard = None;
                        all_off.files = shares::Snapshot::for_test(
                            false,
                            vec![],
                            vec![],
                            vec![],
                            Default::default(),
                        );
                        ui.apply_snapshot(all_off);
                        ui.notifications.suspended.set(true);
                        for &svc in crate::daily_cards_for_platform() {
                            ui.hide_daily_card(svc);
                        }
                    }),
            )
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(1120.), Points(860.)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<FiveCardsWorkbench>());
    let home = core.commit().unwrap().items;

    // 1. All 5 cards render on home, zero section headers, zero hidden pill in topbar.
    for title in ["共享键鼠", "远程桌面", "通用剪贴板", "跨设备通知", "接收文件"] {
        assert!(
            home.iter()
                .any(|item| matches!(item, MountItem::Text { text, .. } if text.text == title)),
            "missing daily card: {title}"
        );
    }
    assert!(!home.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text == "本机共享" || text.text.starts_with("已隐藏 ")
    )));

    // 2. Disabled card stays in place and shows inline "· 隐藏" while keeping "选项 ›".
    let hide_files_btn = find_accessible_view(&home, "隐藏接收文件卡片");
    let after_hide = press(&mut core, hide_files_btn);
    assert!(after_hide.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text == "已隐藏 1 项"
    )));
    assert!(after_hide.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text.contains("已停用并隐藏「接收文件」")
    )));
    assert!(!after_hide.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text == "接收文件"
    )));

    // 3. Clicking Undo in toast restores card and clears topbar hidden pill.
    let after_undo = press(&mut core, find_accessible_view(&after_hide, "撤销隐藏卡片"));
    assert!(after_undo.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text == "接收文件"
    )));
    assert!(!after_undo.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text.starts_with("已隐藏 ")
    )));

    // 4. Hide again, then recall via topbar pill -> Fail-Closed (returns OFF).
    let hidden_again = press(&mut core, find_accessible_view(&after_undo, "隐藏接收文件卡片"));
    let customize = press(
        &mut core,
        find_accessible_view(&hidden_again, "管理已隐藏的首页协作卡片"),
    );
    assert!(customize.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text == "首页协作卡片"
    )));
    let after_recall = press(&mut core, find_accessible_view(&customize, "在首页显示接收文件"));
    assert!(
        after_recall.iter().any(|item| matches!(
            item,
            MountItem::Text { text, .. } if text.text == "首页显示 · 已关闭"
        )),
        "recalling a hidden card must stay Fail-Closed (OFF)"
    );
    let external_enable_btn = find_accessible_view(&home, "__test_external_enable_files");
    let hide_all_btn = find_accessible_view(&home, "__test_hide_all_five");
    let hide_files_after_recall = find_accessible_view(&after_recall, "隐藏接收文件卡片");
    let _back_home = press(&mut core, find_accessible_view(&customize, "关闭"));

    // 5. Zero-ghost invariant: external enable clears hidden state automatically.
    let hidden_for_ghost = press(&mut core, hide_files_after_recall);
    assert!(hidden_for_ghost.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text == "已隐藏 1 项"
    )));
    let after_external = press(&mut core, external_enable_btn);
    assert!(
        !after_external.iter().any(|item| matches!(
            item,
            MountItem::Text { text, .. } if text.text.starts_with("已隐藏 ")
        )),
        "enabled => !hidden must auto-clear hidden state"
    );
    assert!(after_external.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text == "接收文件"
    )));

    // 6. Hiding all 5 cards collapses the grid to 0 and keeps topbar pill at 5.
    let zero_cards = press(&mut core, hide_all_btn);
    assert!(zero_cards.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text == "已隐藏 5 项"
    )));
    for title in ["共享键鼠", "远程桌面", "通用剪贴板", "跨设备通知", "接收文件"] {
        assert!(
            !zero_cards
                .iter()
                .any(|item| matches!(item, MountItem::Text { text, .. } if text.text == title)),
            "all hidden cards should collapse grid: {title}"
        );
    }
}

#[test]
fn active_session_hide_shows_confirm_sheet_before_disabling() {
    #[component]
    fn ActiveFileTransferWorkbench() -> impl IntoElement {
        let ui = product_ui();
        let incoming = make_file_task(
            "active-file-1",
            "receive",
            "remote-device",
            "deck.pdf",
            false,
            FileState::AwaitingApproval,
            0,
            1024,
            None,
            None,
        );
        ui.state.update(|s| {
            if let Some(acl) = s
                .host_features
                .as_mut()
                .and_then(|f| f.local_acl.as_mut())
            {
                for row in &mut acl.services {
                    if row.service == node::AclService::Files {
                        row.enabled = true;
                    }
                }
            }
            s.files = shares::Snapshot::for_test(
                true,
                vec![],
                vec![],
                vec![incoming],
                Default::default(),
            );
        });
        view()
            .flex_col()
            .flex_1()
            .min_h(px(0.0))
            .child(ui.screen_region())
            .child(
                view()
                    .accessible(true)
                    .label("__test_stale_on_snapshot")
                    .on_press(move || {
                        let stale = ui.state.get_untracked();
                        ui.apply_snapshot(stale);
                    }),
            )
            .child(
                view()
                    .accessible(true)
                    .label("__test_confirm_off_snapshot")
                    .on_press(move || {
                        let mut off = ui.state.get_untracked();
                        if let Some(acl) = off
                            .host_features
                            .as_mut()
                            .and_then(|f| f.local_acl.as_mut())
                        {
                            for row in &mut acl.services {
                                if row.service == node::AclService::Files {
                                    row.enabled = false;
                                }
                            }
                        }
                        off.files = shares::Snapshot::for_test(
                            false,
                            vec![],
                            vec![],
                            vec![],
                            Default::default(),
                        );
                        ui.apply_snapshot(off);
                    }),
            )
            .child(
                view()
                    .accessible(true)
                    .label("__test_external_re_enable_files")
                    .on_press(move || {
                        let mut on = ui.state.get_untracked();
                        if let Some(acl) = on
                            .host_features
                            .as_mut()
                            .and_then(|f| f.local_acl.as_mut())
                        {
                            for row in &mut acl.services {
                                if row.service == node::AclService::Files {
                                    row.enabled = true;
                                }
                            }
                        }
                        ui.apply_snapshot(on);
                    }),
            )
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(1120.), Points(860.)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<ActiveFileTransferWorkbench>());
    let home = core.commit().unwrap().items;
    let stale_btn = find_accessible_view(&home, "__test_stale_on_snapshot");
    let confirm_off_btn = find_accessible_view(&home, "__test_confirm_off_snapshot");
    let external_on_btn = find_accessible_view(&home, "__test_external_re_enable_files");

    // Inbound file offer must render exclusively in Live Pill, not in top priority_strip.
    assert!(!home.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text.contains("确认接收后将保存到本机默认接收目录")
    )));
    assert!(home.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text.contains("deck.pdf")
    )));
    find_accessible_view(&home, "拒收");
    find_accessible_view(&home, "接收");

    // Requesting hide while an active/pending transfer exists opens confirmation sheet first.
    let files_sheet = press(&mut core, find_press_node(&home, "接收文件"));
    let confirm = press(
        &mut core,
        find_accessible_view(&files_sheet, "停用并从首页隐藏接收文件"),
    );
    assert!(confirm.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text == "停用并隐藏「接收文件」？"
    )));
    assert!(
        !confirm.iter().any(|item| matches!(
            item,
            MountItem::Text { text, .. } if text.text.starts_with("已隐藏 ")
        )),
        "must not hide before confirmation"
    );

    // Confirming immediately hides the card, shows topbar pill & undo toast even while backend snapshot is still ON.
    let confirmed = press(&mut core, find_press_node(&confirm, "仍停用并隐藏"));
    assert!(confirmed.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text.contains("已停用并隐藏「接收文件」")
    )));
    assert!(
        confirmed.iter().any(|item| matches!(
            item,
            MountItem::Text { text, .. } if text.text == "已隐藏 1 项"
        )),
        "hiding an ON card must immediately update topbar pill"
    );
    assert!(
        !confirmed.iter().any(|item| matches!(
            item,
            MountItem::Text { text, .. } if text.text == "接收文件"
        )),
        "hiding an ON card must immediately remove card from home"
    );

    // An intermediate stale snapshot with enabled=true must NOT wipe the pending hide or repaint cards.
    assert!(core.component_event(stale_btn, EventKind::Press, &EventPayload::None));
    let after_stale = core.commit();
    assert!(
        after_stale.as_ref().is_none_or(|c| !c.items.iter().any(|item| matches!(
            item,
            MountItem::Text { text, .. } if text.text == "接收文件"
        ))),
        "stale ON snapshot must not revert in-flight hide"
    );

    // Once backend confirms disabled=false, card stays hidden; a later external enable=true auto-clears hidden (zero-ghost).
    assert!(core.component_event(confirm_off_btn, EventKind::Press, &EventPayload::None));
    let _ = core.commit();
    let after_re_enable = press(&mut core, external_on_btn);
    assert!(
        after_re_enable.iter().any(|item| matches!(
            item,
            MountItem::Text { text, .. } if text.text == "接收文件"
        )),
        "external enable after disable confirmation must restore card automatically"
    );
}

#[test]
fn files_opts_sheet_displays_persisted_receive_folder() {
    #[component]
    fn CustomFolderWorkbench() -> impl IntoElement {
        let ui = product_ui();
        ui.state.update(|s| {
            if let Some(acl) = s
                .host_features
                .as_mut()
                .and_then(|f| f.local_acl.as_mut())
            {
                for row in &mut acl.services {
                    if row.service == node::AclService::Files {
                        row.enabled = true;
                    }
                }
            }
            let mut files =
                shares::Snapshot::for_test(true, vec![], vec![], vec![], Default::default());
            files.set_test_receive_folder(
                miocube_native::native_client::FileReceiveFolder::ChosenDirectory(
                    std::path::PathBuf::from("/tmp/MioArchive"),
                ),
                std::path::PathBuf::from("/tmp/MioArchive"),
            );
            s.files = files;
        });
        ui.screen_region()
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(1120.), Points(860.)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<CustomFolderWorkbench>());
    let home = core.commit().unwrap().items;
    assert!(home.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text.contains("存至 MioArchive")
    )));

    let sheet = press(&mut core, find_press_node(&home, "接收文件"));
    assert!(sheet.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. } if text.text.contains("/tmp/MioArchive")
    )));
    find_press_node(&sheet, "打开目录");
    find_press_node(&sheet, "恢复默认");
    find_press_node(&sheet, "更改…");
}

#[test]
fn remote_desktop_sheet_custom_upper_bounds_dispatch_patches_and_keep_settings_root_clean() {
    use miocube_types::desktop_stream::PeerStreamCapsPatch;

    static ACTIONS: Mutex<Option<UnboundedReceiver<crate::node::Submission>>> = Mutex::new(None);
    static WORKER: OnceLock<Worker> = OnceLock::new();

    #[component]
    fn RemoteDesktopCustomCapsWorkbench() -> impl IntoElement {
        let base_ui = product_ui();
        let snapshot = base_ui.state.get_untracked();
        let worker = WORKER.get_or_init(|| {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            *ACTIONS.lock().unwrap() = Some(receiver);
            Worker {
                sender,
                state: Arc::new(Mutex::new(Snapshot::default())),
                #[cfg(all(windows, feature = "host-runtime"))]
                active_client: Default::default(),
            }
        });
        let ui = Ui::new(worker, snapshot);
        ui.screen_region()
    }

    let recv_peer_patch = || -> (String, PeerStreamCapsPatch) {
        let action = ACTIONS
            .lock()
            .unwrap()
            .as_mut()
            .expect("actions receiver")
            .try_recv()
            .expect("expected per-peer desktop stream caps action")
            .action;
        match action {
            Action::DesktopStream(desktop_stream::Action::UpdatePeerCaps { peer, patch }) => {
                (peer, patch)
            }
            other => panic!("unexpected action: {:?}", std::mem::discriminant(&other)),
        }
    };

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(1120.), Points(860.)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<RemoteDesktopCustomCapsWorkbench>());
    let home = core.commit().unwrap().items;

    // 0. Device cards on home gallery NEVER render a standalone "看桌面" button.
    assert!(
        !home
            .iter()
            .any(|item| matches!(item, MountItem::Text { text, .. } if text.text == "看桌面")),
        "home device gallery cards must never render a standalone 看桌面 button"
    );

    // 1. Remote Desktop host options sheet stays pure inbound host settings (no viewer custom caps).
    let rd = press(&mut core, find_press_node(&home, "远程桌面"));
    for removed in [
        "观看端自定义上限（可选）",
        "自定义最高帧率",
        "自定义最高码率",
    ] {
        assert!(
            !rd.iter()
                .any(|item| matches!(item, MountItem::Text { text, .. } if text.text == removed)),
            "viewer custom caps must not remain in host remote desktop sheet: {removed}"
        );
    }
    press(&mut core, find_accessible_view(&rd, "关闭"));

    // 2. Open per-device options sheet ("单机选项") and verify lean outbound custom caps controls
    //    (no "以「仅观看」方式看桌面", no preview box, no "恢复默认" button).
    let expanded = press(&mut core, find_press_node(&home, "当前离线 (1 台) · Remote"));
    let peer_sheet = press(&mut core, find_accessible_view(&expanded, "单机选项"));
    for label in ["最高帧率", "最高码率"] {
        assert!(
            peer_sheet
                .iter()
                .any(|item| matches!(item, MountItem::Text { text, .. } if text.text == label)),
            "missing per-device stream cap label in DeviceSheet: {label}"
        );
    }
    for forbidden in ["以「仅观看」方式看桌面", "恢复默认"] {
        assert!(
            !peer_sheet
                .iter()
                .any(|item| matches!(item, MountItem::Text { text, .. } if text.text == forbidden)),
            "forbidden bloat found in lean DeviceSheet: {forbidden}"
        );
    }

    // 3. Click 160 FPS and 150M bitrate presets -> verify exact per-peer UpdatePeerCaps dispatch.
    let fps_160 = find_press_node(&peer_sheet, "160");
    assert!(core.component_event(fps_160, EventKind::Press, &EventPayload::None));
    let (peer_fps, patch_fps) = recv_peer_patch();
    assert!(!peer_fps.is_empty());
    assert_eq!(patch_fps, PeerStreamCapsPatch::CustomMaxFps(Some(160)));

    let bitrate_150 = find_press_node(&peer_sheet, "150M");
    assert!(core.component_event(bitrate_150, EventKind::Press, &EventPayload::None));
    let (peer_br, patch_br) = recv_peer_patch();
    assert_eq!(peer_br, peer_fps);
    assert_eq!(
        patch_br,
        PeerStreamCapsPatch::CustomMaxBitrateMbps(Some(150))
    );

    // 4. Click both "默认" buttons -> verify CustomMaxFps(None) and CustomMaxBitrateMbps(None).
    let defaults = find_all_press_nodes(&peer_sheet, "默认");
    assert_eq!(defaults.len(), 2, "expected two default buttons (fps + bitrate)");
    assert!(core.component_event(defaults[0], EventKind::Press, &EventPayload::None));
    assert_eq!(recv_peer_patch().1, PeerStreamCapsPatch::CustomMaxFps(None));
    assert!(core.component_event(defaults[1], EventKind::Press, &EventPayload::None));
    assert_eq!(
        recv_peer_patch().1,
        PeerStreamCapsPatch::CustomMaxBitrateMbps(None)
    );

    // 5. Close sheet and verify Settings root includes Appearance while keeping custom caps out.
    press(&mut core, find_accessible_view(&peer_sheet, "关闭"));
    let settings = press(&mut core, find_accessible_view(&home, "设置"));
    for expected in ["本机名称", "外观", "进阶能力与调试", "安全、备份与退出网络"] {
        assert!(
            settings.iter().any(
                |item| matches!(item, MountItem::Text { text, .. } if text.text == expected)
            ),
            "missing settings root row: {expected}"
        );
    }
    assert!(!settings.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. }
            if text.text == "自定义最高帧率"
                || text.text == "自定义最高码率"
                || text.text == "观看端自定义上限（可选）"
                || text.text == "本机共享与权限"
                || text.text == "文件保存位置"
    )));
}

#[test]
fn fluent_win11_and_material3_android_skins_mount_native_shells_without_watch_desktop_card_bloat() {
    use crate::theme_v4::{AccentPreset, AppearanceMode, PlatformSkin, ThemeConfig};

    // 1. Windows 11 Fluent 2 shell + Dark theme + Inline SplitView inspector
    #[component]
    fn Win11DarkWorkbench() -> impl IntoElement {
        let ui = product_ui();
        ui.skin_override.set(Some(PlatformSkin::FluentWin11));
        ui.set_theme_config(ThemeConfig {
            appearance: AppearanceMode::Dark,
            accent: AccentPreset::Teal,
            use_dynamic_system_accent: false,
        });
        ui.screen_region()
    }

    let mut win_core = Core::new(ApproxTextEngine, Size::new(Points(1240.), Points(860.)));
    win_core.set_content_culling(false);
    win_core.mount_root(&element::Root::of::<Win11DarkWorkbench>());
    let win_home = win_core.commit().unwrap().items;
    assert!(
        !win_home
            .iter()
            .any(|item| matches!(item, MountItem::Text { text, .. } if text.text == "看桌面")),
        "Win11 device gallery must never render a standalone 看桌面 button"
    );
    let win_expanded = press(
        &mut win_core,
        find_press_node(&win_home, "当前离线 (1 台) · Remote"),
    );
    let win_split = press(&mut win_core, find_accessible_view(&win_expanded, "单机选项"));
    for expected in ["最高帧率", "最高码率", "高级权限与成员治理"] {
        assert!(
            win_split
                .iter()
                .any(|item| matches!(item, MountItem::Text { text, .. } if text.text == expected)),
            "Win11 Inline SplitView missing expected item: {expected}"
        );
    }

    // 2. Android 16 Material 3 Expressive shell + LocalHost tab filtering out desktop-only KVM
    #[component]
    fn AndroidM3Workbench() -> impl IntoElement {
        let ui = product_ui();
        ui.skin_override.set(Some(PlatformSkin::Material3Android));
        ui.set_theme_config(ThemeConfig {
            appearance: AppearanceMode::Dark,
            accent: AccentPreset::Indigo,
            use_dynamic_system_accent: true,
        });
        ui.screen_region()
    }

    let mut and_core = Core::new(ApproxTextEngine, Size::new(Points(412.), Points(915.)));
    and_core.set_content_culling(false);
    and_core.mount_root(&element::Root::of::<AndroidM3Workbench>());
    let and_home = and_core.commit().unwrap().items;
    assert!(
        !and_home
            .iter()
            .any(|item| matches!(item, MountItem::Text { text, .. } if text.text == "看桌面")),
        "Android device gallery must never render a standalone 看桌面 button"
    );
    let and_local = press(&mut and_core, find_press_node(&and_home, "本机"));
    assert!(
        !and_local
            .iter()
            .any(|item| matches!(item, MountItem::Text { text, .. } if text.text == "共享键鼠")),
        "Android LocalHost tab must exclude desktop-only 共享键鼠"
    );
    for mobile_cap in ["远程桌面", "通用剪贴板", "跨设备通知", "接收文件"] {
        assert!(
            and_local
                .iter()
                .any(|item| matches!(item, MountItem::Text { text, .. } if text.text == mobile_cap)),
            "Android LocalHost tab missing mobile capability: {mobile_cap}"
        );
    }
}

#[cfg(feature = "host-runtime")]
#[test]
fn causal_diag_pure_lan_stays_green_and_slow_peer_dismissal_persists() {
    use crate::diag_slots::{
        DiagStepTone, PeerHealthTone, evaluate_global_checkup, evaluate_peer_checkup,
        evaluate_topbar_health, peer_health_badge,
    };
    use miocube_types::host_ipc::LocalApiNetcheckSummary;

    #[component]
    fn PureLanAndDismissProbe() -> impl IntoElement {
        let ui = product_ui();
        let network = links::tests::test_network(0);
        let peer_ep = links::tests::test_peer(1);
        let peer_id = peer_ep.to_string();

        ui.state.update(|s| {
            s.devices = vec![
                node::Device {
                    id: links::tests::test_peer(0).to_string(),
                    display_name: Some("MAIN".into()),
                    own: true,
                    administrator: true,
                },
                node::Device {
                    id: peer_id.clone(),
                    display_name: Some("OfficeMac".into()),
                    own: false,
                    administrator: false,
                },
            ];
            // Simulate pure-LAN mDNS offline from WAN (`LocalApiNetcheckSummary::Offline`),
            // while an active `"private-lan"` QUIC session is connected at 2ms!
            s.netcheck = node::NetcheckState::Ready(node::NetcheckReport {
                captured_at_unix_ms: 2_000,
                udp_available: false,
                local_ipv4: Some(true),
                local_ipv6: Some(false),
                ipv4: None,
                ipv6: None,
                mapping_varies_by_dest_ip: None,
                hairpinning: None,
                upnp: None,
                nat_pmp: None,
                pcp: None,
                preferred_relay: None,
                relays: Vec::new(),
                https_observations: Vec::new(),
                captive_portal_suspected: Some(false),
                summary_zh: "未观测到外网连接".into(),
                summary_code: LocalApiNetcheckSummary::Offline,
                diagnostics_redacted: true,
            });
            s.links = links::Snapshot::from_test_parts(
                Some(MemberLinks {
                    network,
                    peers: vec![MemberLink {
                        peer: peer_ep,
                        display_name: Some("OfficeMac".into()),
                        session: Some(MemberLinkSession {
                            id: Some("sess-lan".into()),
                            paths: vec![MemberLinkPath {
                                id: "lan-0".into(),
                                kind: MemberPathKind::Direct,
                                selected: true,
                                address_scope: Some(miocube_native::AddressScope::PrivateLan),
                                relay_via: None,
                                quality: MemberPathQuality {
                                    rtt_us: Some(2_000),
                                    lost_packets: Some(0),
                                },
                            }],
                        }),
                    }],
                    member_data_relay_enabled: true,
                    member_data_relay_available: true,
                }),
                None,
            );
        });

        // 1. Pure-LAN online device MUST keep topbar & global checkup calm Green!
        let top = evaluate_topbar_health(ui);
        assert_eq!(top.tone, DiagStepTone::Green);
        assert!(!top.has_blocking_fault);
        let global = evaluate_global_checkup(ui);
        assert_eq!(global.tone, DiagStepTone::Green);
        assert!(global.lan_only_online);
        let peer_lan = evaluate_peer_checkup(ui, &peer_id);
        assert_eq!(peer_lan.tone, DiagStepTone::Green);

        // 2. Fast relay (<80ms) stays calm Normal, whereas slow relay (>=80ms) is SlowRelay
        //    and persists `×` dismissal until recovery.
        ui.state.update(|s| {
            s.links.refresh(
                2,
                Some(MemberLinks {
                    network,
                    peers: vec![MemberLink {
                        peer: peer_ep,
                        display_name: Some("OfficeMac".into()),
                        session: Some(MemberLinkSession {
                            id: Some("sess-fast-relay".into()),
                            paths: vec![MemberLinkPath {
                                id: "relay-fast".into(),
                                kind: MemberPathKind::Relay,
                                selected: true,
                                address_scope: None,
                                relay_via: None,
                                quality: MemberPathQuality {
                                    rtt_us: Some(35_000),
                                    lost_packets: Some(0),
                                },
                            }],
                        }),
                    }],
                    member_data_relay_enabled: true,
                    member_data_relay_available: true,
                }),
            );
        });
        assert_eq!(
            peer_health_badge(ui, &peer_id).tone,
            PeerHealthTone::Normal,
            "<80ms fast relay must not false-alarm amber"
        );

        ui.state.update(|s| {
            s.links.refresh(
                3,
                Some(MemberLinks {
                    network,
                    peers: vec![MemberLink {
                        peer: peer_ep,
                        display_name: Some("OfficeMac".into()),
                        session: Some(MemberLinkSession {
                            id: Some("sess-slow-relay".into()),
                            paths: vec![MemberLinkPath {
                                id: "relay-slow".into(),
                                kind: MemberPathKind::Relay,
                                selected: true,
                                address_scope: None,
                                relay_via: None,
                                quality: MemberPathQuality {
                                    rtt_us: Some(168_000),
                                    lost_packets: Some(0),
                                },
                            }],
                        }),
                    }],
                    member_data_relay_enabled: true,
                    member_data_relay_available: true,
                }),
            );
        });
        let slow_badge = peer_health_badge(ui, &peer_id);
        assert_eq!(slow_badge.tone, PeerHealthTone::SlowRelay);
        assert!(slow_badge.dismissible_slow);

        ui.dismiss_slow_peer(peer_id.clone());
        let silenced_badge = peer_health_badge(ui, &peer_id);
        assert_eq!(silenced_badge.tone, PeerHealthTone::Normal);
        assert!(!silenced_badge.dismissible_slow);

        ui.screen_region()
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(1024.), Points(720.)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<PureLanAndDismissProbe>());
    let _ = core.commit();
}

//! Virtual-network control RPCs on the existing UserCompanion connection.

use super::{apply_peer_rules, rpc};
use crate::node::Action;
use miocube_native::native_client::ClientError;
use miocube_types::{
    VerifyingKeyId,
    host_ipc::{HostControl, UserControlRequest as Request, UserControlResponse as Response},
    virtual_network::{SubnetAcceptMode, VirtualNetworkAclSnapshotDto, VirtualNetworkStatusDto},
};

pub(super) async fn virtual_network_status(
    control: &dyn HostControl,
) -> Result<VirtualNetworkStatusDto, ClientError> {
    match rpc(control, Request::VirtualNetworkStatus).await? {
        Response::VirtualNetworkStatus { status } => Ok(status),
        _ => Err("后台服务未返回虚拟组网状态。".into()),
    }
}

pub(super) async fn subnet_conflicts(
    control: &dyn HostControl,
    query: miocube_types::virtual_network::SubnetConflictQuery,
) -> Result<crate::node::ConflictDetail, ClientError> {
    let request = Request::SubnetConflicts {
        query: query.clone(),
    };
    match rpc(control, request).await? {
        Response::SubnetConflicts { page } if page.revision == query.revision => {
            Ok((query, std::sync::Arc::new(page)))
        }
        _ => Err("路由已变化，请刷新虚拟组网状态。".into()),
    }
}

pub(super) async fn virtual_network_acl(
    control: &dyn HostControl,
    provider: Option<VerifyingKeyId>,
) -> Result<VirtualNetworkAclSnapshotDto, ClientError> {
    match rpc(control, Request::VirtualNetworkAcl { provider }).await? {
        Response::VirtualNetworkAcl { snapshot } => Ok(snapshot),
        _ => Err("后台服务未返回虚拟组网访问规则。".into()),
    }
}

pub(super) async fn perform_virtual_network(
    control: &dyn HostControl,
    action: Action,
) -> Result<(), ClientError> {
    let request = match action {
        Action::RefreshVirtualNetwork | Action::RefreshVirtualNetworkAcl { .. } => return Ok(()),
        Action::SetVirtualNetworkEnabled(enabled) => Request::SetVirtualNetworkEnabled { enabled },
        Action::SetVirtualNetworkPool {
            ipv4_cidr,
            ipv6_ula,
        } => Request::SetVirtualNetworkPool {
            ipv4_cidr,
            ula_prefix: ipv6_ula,
        },
        Action::ClaimVirtualIpConflict { ipv4, ipv6 } => Request::ClaimVirtualIp { ipv4, ipv6 },
        #[cfg(target_os = "android")]
        Action::AdvertiseSubnetRoute { .. } | Action::ReconfirmSubnetRoute { .. } => {
            return Err("Wi-Fi 网段必须在本机确认。".into());
        }
        #[cfg(not(target_os = "android"))]
        Action::AdvertiseSubnetRoute {
            cidr,
            route_id,
            label,
            backup_for,
            auto_approve,
            initial_rules,
        } => {
            let response = rpc(
                control,
                Request::AdvertiseSubnetRoute {
                    prefix: cidr,
                    route_id,
                    backup_for_route_id: backup_for.clone(),
                    label,
                },
            )
            .await?;
            if !auto_approve {
                return match response {
                    Response::Ok
                    | Response::Message { .. }
                    | Response::SubnetOfferCreated { .. } => Ok(()),
                    _ => Err("后台服务返回了意外的虚拟组网响应。".into()),
                };
            }
            let Response::SubnetOfferCreated { offer_id } = response else {
                return Err("后台服务未返回子网宣告编号。".into());
            };
            let approve_response = rpc(
                control,
                Request::ApproveSubnetRoute {
                    offer_id,
                    approve_as_backup_for: backup_for,
                    priority: None,
                },
            )
            .await?;
            if initial_rules.is_empty() {
                return match approve_response {
                    Response::Ok
                    | Response::Message { .. }
                    | Response::SubnetRouteApproved { .. } => Ok(()),
                    _ => Err("后台服务返回了意外的虚拟组网响应。".into()),
                };
            }
            let Response::SubnetRouteApproved {
                route_id: approved_route_id,
                ..
            } = approve_response
            else {
                return Err("后台服务未返回已批准的子网路由编号。".into());
            };
            for rule in initial_rules {
                let crate::node::InitialSubnetRuleSpec {
                    peers,
                    sub_prefix,
                    selector,
                    effect,
                } = rule;
                apply_peer_rules(peers, |peer| {
                    write(
                        control,
                        Request::SetSubnetRule {
                            provider: None,
                            route_id: approved_route_id.clone(),
                            peer,
                            sub_prefix: sub_prefix.clone(),
                            selector: selector.clone(),
                            effect: Some(effect),
                        },
                    )
                })
                .await?;
            }
            return Ok(());
        }
        Action::WithdrawSubnetRoute { offer_id } => Request::WithdrawSubnetRoute { offer_id },
        Action::ApproveSubnetRoute {
            offer_id,
            provider,
            route_id,
            priority,
            initial_rules,
        } => {
            let approve_response = rpc(
                control,
                Request::ApproveSubnetRoute {
                    offer_id,
                    approve_as_backup_for: route_id,
                    priority,
                },
            )
            .await?;
            if initial_rules.is_empty() {
                return match approve_response {
                    Response::Ok
                    | Response::Message { .. }
                    | Response::SubnetRouteApproved { .. } => Ok(()),
                    _ => Err("后台服务返回了意外的虚拟组网响应。".into()),
                };
            }
            let Response::SubnetRouteApproved {
                route_id: approved_route_id,
                ..
            } = approve_response
            else {
                return Err("后台服务未返回已批准的子网路由编号。".into());
            };
            for rule in initial_rules {
                let crate::node::InitialSubnetRuleSpec {
                    peers,
                    sub_prefix,
                    selector,
                    effect,
                } = rule;
                apply_peer_rules(peers, |peer| {
                    write(
                        control,
                        Request::SetSubnetRule {
                            provider,
                            route_id: approved_route_id.clone(),
                            peer,
                            sub_prefix: sub_prefix.clone(),
                            selector: selector.clone(),
                            effect: Some(effect),
                        },
                    )
                })
                .await?;
            }
            return Ok(());
        }
        Action::RevokeSubnetRoute { offer_id } => Request::RevokeSubnetRoute { offer_id },
        Action::AcceptSubnetRoute {
            route_id,
            mode,
            preferred_provider,
        } => {
            let preferred_provider = preferred_provider
                .as_deref()
                .map(|s| s.parse::<miocube_types::NodeId>())
                .transpose()
                .map_err(|_| "首选出口节点 ID 格式无效。")?;
            Request::AcceptSubnetRoute {
                route_id,
                enabled: true,
                via6: mode == SubnetAcceptMode::Via6,
                preferred_provider,
            }
        }
        Action::UnacceptSubnetRoute { route_id } => Request::AcceptSubnetRoute {
            route_id,
            enabled: false,
            via6: false,
            preferred_provider: None,
        },
        Action::SetVirtualIpRule {
            provider,
            peers,
            selector,
            effect,
        } => {
            return apply_peer_rules(peers, |peer| {
                write(
                    control,
                    Request::SetVirtualIpRule {
                        provider,
                        peer,
                        selector: selector.clone(),
                        effect,
                    },
                )
            })
            .await;
        }
        Action::SetSubnetRule {
            provider,
            route_id,
            peers,
            sub_prefix,
            selector,
            effect,
        } => {
            return apply_peer_rules(peers, |peer| {
                write(
                    control,
                    Request::SetSubnetRule {
                        provider,
                        route_id: route_id.clone(),
                        peer,
                        sub_prefix: sub_prefix.clone(),
                        selector: selector.clone(),
                        effect,
                    },
                )
            })
            .await;
        }
        _ => unreachable!("non-virtual-network action"),
    };
    write(control, request).await
}

async fn write(control: &dyn HostControl, request: Request) -> Result<(), ClientError> {
    match rpc(control, request).await? {
        Response::Ok
        | Response::Message { .. }
        | Response::VirtualNetworkStatus { .. }
        | Response::VirtualNetworkAcl { .. }
        | Response::SubnetRouteAcceptance { .. }
        | Response::SubnetOfferCreated { .. }
        | Response::SubnetRouteApproved { .. } => Ok(()),
        _ => Err("后台服务返回了意外的虚拟组网响应。".into()),
    }
}

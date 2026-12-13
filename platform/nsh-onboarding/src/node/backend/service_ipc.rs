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
        // Conn #1 has no request for a signed conflict claim.
        Action::ClaimVirtualIpConflict { .. } => {
            return Err("后台服务控制协议暂不支持重新申领虚拟地址。".into());
        }
        #[cfg(target_os = "android")]
        Action::AdvertiseSubnetRoute { .. } | Action::ReconfirmSubnetRoute { .. } => {
            return Err("Wi-Fi 网段必须在本机确认。".into());
        }
        #[cfg(not(target_os = "android"))]
        Action::AdvertiseSubnetRoute {
            cidr,
            label,
            backup_for,
        } => Request::AdvertiseSubnetRoute {
            prefix: cidr,
            route_id: None,
            backup_for_route_id: backup_for,
            label,
        },
        Action::WithdrawSubnetRoute { offer_id } => Request::WithdrawSubnetRoute { offer_id },
        Action::ApproveSubnetRoute {
            offer_id,
            route_id,
            priority,
        } => Request::ApproveSubnetRoute {
            offer_id,
            approve_as_backup_for: route_id,
            priority,
        },
        Action::RevokeSubnetRoute { offer_id } => Request::RevokeSubnetRoute { offer_id },
        Action::AcceptSubnetRoute {
            route_id,
            mode,
            preferred_provider,
        } => {
            if preferred_provider.is_some() {
                return Err("后台服务控制协议暂不支持指定首选提供者。".into());
            }
            Request::AcceptSubnetRoute {
                route_id,
                enabled: true,
                via6: mode == SubnetAcceptMode::Via6,
            }
        }
        Action::UnacceptSubnetRoute { route_id } => Request::AcceptSubnetRoute {
            route_id,
            enabled: false,
            via6: false,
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

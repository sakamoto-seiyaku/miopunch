use std::net::Ipv4Addr;

use iroh::endpoint::RestrictedEndpoint;
use miopunch_native_probe::native_network::NativeNetwork;

use crate::common::local_direct_resource_config;

#[path = "manual_admission.rs"]
mod manual_admission;
#[path = "native_restricted_admission.rs"]
mod native_restricted_admission;
#[path = "precode.rs"]
mod precode;

async fn bind_local_endpoint(node: &NativeNetwork) -> RestrictedEndpoint {
    node.save_resource_configuration(&local_direct_resource_config())
        .unwrap();
    node.bind_endpoint(Ipv4Addr::LOCALHOST).await.unwrap()
}

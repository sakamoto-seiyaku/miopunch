use std::path::Path;

use miopunch_native_probe::{manual_admission::ManualInvitation, native_network::NativeNetwork};

use crate::common::local_direct_resource_config;

#[path = "network_migration.rs"]
mod network_migration;
#[path = "network_recovery.rs"]
mod network_recovery;
#[path = "offline_replica.rs"]
mod offline_replica;

async fn create_local_node(path: impl AsRef<Path>) -> NativeNetwork {
    let node = NativeNetwork::create(path).await.unwrap();
    node.save_resource_configuration(&local_direct_resource_config())
        .unwrap();
    node
}

async fn join_local_node(path: impl AsRef<Path>, invitation: ManualInvitation) -> NativeNetwork {
    let node = NativeNetwork::join(path, invitation).await.unwrap();
    node.save_resource_configuration(&local_direct_resource_config())
        .unwrap();
    node
}

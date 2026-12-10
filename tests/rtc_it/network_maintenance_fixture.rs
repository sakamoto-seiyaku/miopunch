//! Shared real-node admission and replica fixtures for maintenance tests.

#[path = "../support/native_connections.rs"]
#[allow(dead_code)]
pub(super) mod native_connections;

pub(super) use crate::member_signaling_fixture::join;
#[cfg(target_os = "linux")]
use iroh::endpoint::Connection;
#[cfg(target_os = "linux")]
use miopunch_native_probe::native_network::NativeNetwork;
#[cfg(target_os = "linux")]
use std::sync::Arc;
use std::time::Duration;

#[cfg(target_os = "linux")]
pub(super) struct ObserveReplica {
    pub(super) node: Arc<NativeNetwork>,
    pub(super) syncs: Arc<std::sync::atomic::AtomicUsize>,
}
#[cfg(target_os = "linux")]
impl std::fmt::Debug for ObserveReplica {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ObserveReplica")
    }
}
#[cfg(target_os = "linux")]
impl iroh::protocol::ProtocolHandler for ObserveReplica {
    async fn accept(&self, connection: Connection) -> Result<(), iroh::protocol::AcceptError> {
        while self.node.serve_replica(&connection).await.is_ok() {
            self.syncs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        Ok(())
    }
}

pub(super) async fn wait_neighbors(
    node: &miopunch_native_probe::network_maintenance::MaintainedNetwork,
    count: usize,
) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if node.maintenance_status().neighbors.len() == count {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("real neighbor state");
}

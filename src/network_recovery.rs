//! Serve durable replica recovery over a committed IP path.
use crate::{
    control_protocol::OwnedControl,
    native_network::NativeNetwork,
    offline_replica::ReplicaError,
    resources::ResourceEndpoint,
};
use iroh::TransportAddr;
use std::{net::SocketAddr, time::Duration};

pub const RECOVERY_REPLICA_ALPN: &[u8] = b"miopunch/recovery-replica/1";
const PATH_TIMEOUT: Duration = Duration::from_secs(12);

pub(crate) async fn commit_ip(
    resources: &ResourceEndpoint,
    connection: &(impl OwnedControl + ?Sized),
    udp_hints: &[SocketAddr],
) -> Result<(), ReplicaError> {
    if !resources.recovery_udp_allowed() {
        return Err(ReplicaError::Rejected);
    }
    let handle = connection.retain_control().path_handle(resources.endpoint());
    let timeout =
        PATH_TIMEOUT.min(crate::connection_budget::remaining(connection.caller_deadline()));
    tokio::time::timeout(timeout, async {
        if connection.side().is_client()
            && !handle.paths().iter().any(|path| path.remote_addr().is_ip())
        {
            // Restricted recovery does not start automatic traversal. Only
            // the dialer can open an explicit UDP path on this connection.
            for &remote in udp_hints {
                let _ = handle.open_data_path(remote).await;
            }
        }
        handle
            .paths_stream()
            .wait_any(|path| path.remote_addr().is_ip())
            .await
            .ok_or(ReplicaError::Transport)?;
        handle
            .commit_data_path()
            .await
            .map_err(|_| ReplicaError::Transport)?;
        // The commit installs the IP-only packet filter and retires custom
        // carriers. An iroh relay may still appear as an open QUIC path.
        for path in handle.paths().iter() {
            if matches!(path.remote_addr(), TransportAddr::Relay(_)) {
                // The peer may have already abandoned this path.
                let _ = path.close();
            }
        }
        let mut paths = handle.paths_stream();
        let snapshot = paths
            .wait_none(|path| !path.remote_addr().is_ip())
            .await
            .ok_or(ReplicaError::Transport)?;
        if snapshot.is_empty() || connection.close_reason().is_some() {
            return Err(ReplicaError::Transport);
        }
        Ok(())
    })
    .await
    .unwrap_or(Err(ReplicaError::Transport))
}

impl NativeNetwork {
    /// The online member's router handler. Secret possession is restricted
    /// bootstrap access; a new/removed identity receives no history manifest.
    pub async fn serve_network_recovery(
        &self,
        resources: &ResourceEndpoint,
        connection: &(impl OwnedControl + ?Sized),
    ) -> Result<(), ReplicaError> {
        let records = self.management_history().await?;
        self.serve_recovery_records(resources, connection, &records)
            .await
    }

    #[cfg(feature = "replica-test-hooks")]
    pub async fn serve_network_recovery_fixture(
        &self,
        resources: &ResourceEndpoint,
        connection: &(impl OwnedControl + ?Sized),
        records: &[crate::management_store::ManagementRecord],
    ) -> Result<(), ReplicaError> {
        self.serve_recovery_records(resources, connection, records)
            .await
    }

    async fn serve_recovery_records(
        &self,
        resources: &ResourceEndpoint,
        connection: &(impl OwnedControl + ?Sized),
        records: &[crate::management_store::ManagementRecord],
    ) -> Result<(), ReplicaError> {
        let result = async {
            if resources.endpoint().id().as_bytes() != self.node_key.verifying_key().as_bytes()
                || connection.alpn() != RECOVERY_REPLICA_ALPN
                || !self.gate.allows_member_path_upgrade(connection)
            {
                return Err(ReplicaError::Rejected);
            }
            commit_ip(resources, connection, &[]).await?;
            self.serve_replica_records(connection, records).await?;
            // Retain the provider's handle until the receiver observes its final
            // acknowledgement and closes; dropping it earlier can discard ACK.
            tokio::time::timeout(PATH_TIMEOUT, connection.revocation_handle().closed())
                .await
                .map_err(|_| ReplicaError::Transport)?;
            Ok(())
        }
        .await;
        if result.is_err() {
            connection.close(0u32.into(), b"startup recovery rejected");
        }
        result
    }
}

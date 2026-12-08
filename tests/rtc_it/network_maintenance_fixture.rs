//! Shared real-node admission, replica and discovery fixtures for maintenance tests.

#[path = "../support/native_connections.rs"]
#[allow(dead_code)]
pub(super) mod native_connections;

use crate::common::local_custom_resource_config;
#[cfg(target_os = "linux")]
use iroh::endpoint::Connection;
use miopunch_native_probe::{
    admission_gate::ADMISSION_REQUEST_ALPN, manual_admission::ManualExchange,
    native_network::NativeNetwork,
};
use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

pub(super) async fn join(admin: &mut NativeNetwork, path: &std::path::Path) -> NativeNetwork {
    let mut node = NativeNetwork::join(path, admin.manual_invitation().unwrap())
        .await
        .unwrap();
    // Restrict fresh stores before binding; later steps can select their own loopback resources.
    for peer in [&*admin, &node] {
        if peer.resource_configuration().unwrap().replacement.is_none() {
            peer.save_resource_configuration(&local_custom_resource_config(vec![], true))
                .unwrap();
        }
    }
    let ae = admin.bind_endpoint(Ipv4Addr::LOCALHOST).await.unwrap();
    let ne = node.bind_endpoint(Ipv4Addr::LOCALHOST).await.unwrap();
    let (client, server) = native_connections::control_pair(&ne, &ae, ADMISSION_REQUEST_ALPN).await;
    let (request, served) = tokio::join!(
        node.request_manual_admission(&client),
        admin.serve_manual_admission(&server)
    );
    assert!(matches!(request.unwrap(), ManualExchange::AwaitingApproval));
    served.unwrap();
    let request = admin.manual_requests().await.unwrap().pop().unwrap();
    admin.approve_manual_admission(&request).await.unwrap();
    let receiver = async {
        let ManualExchange::Materials(material) =
            node.request_manual_admission(&client).await.unwrap()
        else {
            panic!("approval")
        };
        node.complete_manual_admission(material).await.unwrap();
    };
    let (_, served) = tokio::join!(receiver, admin.serve_manual_admission(&server));
    served.unwrap();
    ne.close().await;
    ae.close().await;
    node
}

pub(super) async fn observe_queries(
    broker: SocketAddr,
    node: &NativeNetwork,
) -> (
    Arc<std::sync::Mutex<Vec<std::time::Instant>>>,
    tokio::task::JoinHandle<()>,
) {
    use rumqttc::{AsyncClient, Event, MqttOptions, Packet, QoS};
    use sha2::{Digest, Sha256};

    // The loopback broker routes exact topics. These fresh networks use
    // generation zero; subscribe to that network's discovery query topic.
    let mut namespace = Sha256::new();
    namespace.update(b"miopunch/mqtt-discovery/1\0");
    namespace.update(node.status().anchor.root.as_bytes());
    namespace.update(0u64.to_be_bytes());
    let query_topic = format!(
        "miopunch/bootstrap/1/{}/query",
        hex::encode(namespace.finalize())
    );
    let options = MqttOptions::new(
        format!("mio49-observer-{}", rand::random::<u64>()),
        broker.ip().to_string(),
        broker.port(),
    );
    let (client, mut events) = AsyncClient::new(options, 32);
    client
        .subscribe(query_topic, QoS::AtMostOnce)
        .await
        .unwrap();
    loop {
        if matches!(
            events.poll().await.unwrap(),
            Event::Incoming(Packet::SubAck(_))
        ) {
            break;
        }
    }
    let observed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let records = observed.clone();
    let task = tokio::spawn(async move {
        while let Ok(event) = events.poll().await {
            if let Event::Incoming(Packet::Publish(message)) = event {
                if message.payload.starts_with(b"MDQ1") {
                    records.lock().unwrap().push(std::time::Instant::now());
                }
            }
        }
    });
    (observed, task)
}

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

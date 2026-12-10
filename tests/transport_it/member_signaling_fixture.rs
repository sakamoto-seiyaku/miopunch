//! A real one-hop signaling carrier over admitted outer member connections.
#![allow(dead_code)] // Each integration shard uses a different subset.

use crate::common::local_custom_resource_config;
use iroh::{
    Endpoint, EndpointAddr, SecretKey, TransportAddr,
    endpoint::{PortmapperConfig, RestrictedEndpoint, presets},
};
use miopunch_native_probe::{
    admission_gate::{ProtocolScope, ADMISSION_REQUEST_ALPN},
    manual_admission::ManualExchange,
    member_transport::{MemberForwarder, MemberSignalingTransport, SignalingLease},
    native_network::NativeNetwork,
};
use std::{net::Ipv4Addr, path::Path, sync::Arc, time::Duration};

#[path = "../support/native_connections.rs"]
mod native_connections;

pub(crate) const LINK_ALPN: &[u8] = b"miopunch/test-member-signaling-link/1";
pub(crate) const LEASE: Duration = Duration::from_secs(90);

pub(crate) async fn join(admin: &mut NativeNetwork, path: &std::path::Path) -> NativeNetwork {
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

/// Admit the forwarding peer and synchronize the other member's view of it.
pub(crate) async fn admit_forwarder(
    admin: &mut NativeNetwork,
    other: &mut NativeNetwork,
    path: &Path,
) -> NativeNetwork {
    let forwarder = join(admin, path).await;
    for record in admin.management_history().await.unwrap() {
        other
            .ingest_management_record(record.header(), record.body())
            .await
            .unwrap();
    }
    forwarder
}

pub(crate) fn carrier(
    via: iroh::EndpointId,
    node: &NativeNetwork,
) -> Arc<MemberSignalingTransport> {
    let gate = node.admission_gate();
    gate.register_protocol(LINK_ALPN, ProtocolScope::Member);
    Arc::new(MemberSignalingTransport::new(via, gate))
}

pub(crate) fn contact(transport: &MemberSignalingTransport, id: iroh::EndpointId) -> EndpointAddr {
    EndpointAddr::new(id).with_addrs([TransportAddr::Custom(transport.address().unwrap())])
}

/// Bind only the fixture's outer hop, without applying the inner endpoint's
/// saved transport restrictions or changing them on disk.
pub(crate) async fn bind_outer(node: &NativeNetwork, fixture_dir: &Path) -> RestrictedEndpoint {
    let key = zeroize::Zeroizing::new(std::fs::read(fixture_dir.join("node.key")).unwrap());
    let key = SecretKey::from_bytes(key.as_slice().try_into().expect("fixture node key"));
    assert_eq!(key.public().as_bytes(), node.status().node_id.as_bytes());
    let gate = node.admission_gate();
    gate.register_protocol(LINK_ALPN, ProtocolScope::Member);
    gate.configure(
        Endpoint::builder(presets::Minimal)
            .secret_key(key)
            .alpns(vec![LINK_ALPN.to_vec()])
            .portmapper_config(PortmapperConfig::Disabled)
            .clear_ip_transports()
            .bind_addr((Ipv4Addr::LOCALHOST, 0))
            .unwrap(),
    )
    .bind()
    .await
    .unwrap()
}

/// The forwarding links can live on separate endpoints with the same durable
/// identity so faulting a tested transport does not also sever its control path.
pub(crate) struct ForwardingMember {
    node: NativeNetwork,
    endpoint: miopunch_native_probe::resources::ResourceEndpoint,
    forwarder: MemberForwarder,
    leases: Vec<SignalingLease>,
    outer_endpoints: Vec<RestrictedEndpoint>,
}

impl ForwardingMember {
    pub(crate) async fn new(node: NativeNetwork) -> Self {
        node.admission_gate()
            .register_protocol(LINK_ALPN, ProtocolScope::Member);
        let mut config = local_custom_resource_config(vec![], true);
        config.tcp_listen = Some((Ipv4Addr::LOCALHOST, 0).into());
        node.save_resource_configuration(&config).unwrap();
        let endpoint = node
            .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        endpoint.endpoint().set_alpns(vec![LINK_ALPN.to_vec()]);
        let forwarder = MemberForwarder::new(node.admission_gate());
        Self {
            node,
            endpoint,
            forwarder,
            leases: Vec::new(),
            outer_endpoints: Vec::new(),
        }
    }

    pub(crate) fn carrier(&self, node: &NativeNetwork) -> Arc<MemberSignalingTransport> {
        carrier(self.endpoint.endpoint().id(), node)
    }

    /// Use the saved resource policy when it already allows the outer hop.
    pub(crate) async fn attach(
        &mut self,
        node: &NativeNetwork,
        transport: &MemberSignalingTransport,
    ) {
        let endpoint = node.bind_endpoint(Ipv4Addr::LOCALHOST).await.unwrap();
        self.attach_endpoint(endpoint, transport).await;
    }

    pub(crate) async fn attach_endpoint(
        &mut self,
        endpoint: RestrictedEndpoint,
        transport: &MemberSignalingTransport,
    ) {
        let peer = self.endpoint.endpoint();
        let target = EndpointAddr::new(peer.id()).with_addrs(
            peer.bound_sockets()
                .into_iter()
                .filter(|addr| addr.is_ipv4() && addr.ip().is_loopback())
                .map(TransportAddr::Ip)
                .chain(self.endpoint.tcp_listen_addrs().into_iter().map(|addr| {
                    TransportAddr::Custom(
                        miopunch_native_probe::tcp_transport::TcpTransport::address(addr),
                    )
                })),
        );
        let index = self.outer_endpoints.len();
        let (client, server) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                async {
                    endpoint
                        .connect(target, LINK_ALPN)
                        .await
                        .expect("dial forwarding member")
                },
                async {
                    peer.accept()
                        .await
                        .expect("forwarding endpoint is still accepting")
                        .await
                        .expect("admit forwarding client")
                }
            )
        })
        .await
        .expect("outer connection to admitted forwarding member");
        let (local, remote) = tokio::join!(
            transport.attach(&client, LEASE),
            self.forwarder.accept_link(&server, LEASE),
        );
        self.leases.extend([local.unwrap(), remote.unwrap()]);
        self.outer_endpoints.push(endpoint);
        assert_eq!(self.forwarder.active_links(), index + 1);
    }

    pub(crate) async fn retire(&mut self) {
        for lease in &mut self.leases {
            lease.close().await;
        }
        assert_eq!(self.forwarder.active_links(), 0);
    }

    pub(crate) async fn close(mut self) {
        self.retire().await;
        for endpoint in self.outer_endpoints {
            endpoint.close().await;
        }
        self.endpoint.close().await;
        self.node.close().await;
    }
}

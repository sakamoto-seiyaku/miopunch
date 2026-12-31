#![allow(dead_code)]

//! In-process network fixtures for the L2 integration suites.

use std::{
    collections::BTreeSet,
    future::Future,
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use iroh::{
    Endpoint, EndpointAddr, SecretKey,
    endpoint::{RestrictedEndpoint, presets},
};
use iroh_relay::server::{RelayConfig, Server, ServerConfig};
use miocube_native::{
    admission_gate::{AdmissionGate, ProtocolScope},
    admission_proof::{AdmissionScope, AdmissionSecret},
    forwarding::{Protocol, ServeRule},
    member_transport::{MemberForwarder, MemberSignalingTransport, SignalingLease},
    native_client::{ClientError, NativeClient},
    native_network::NativeNetwork,
    resources::{Resource, ResourceConfig, ResourceTable, ResourceUse},
    service_policy::{Service, ServiceRule},
};
use p2panda_core::{Hash, VerifyingKey};
pub async fn grant_member_service(
    provider: &NativeClient,
    service: Service,
    peers: impl IntoIterator<Item = VerifyingKey>,
) -> Result<Hash, ClientError> {
    let previous = provider.service_rule_status(service).await?.revision;
    provider
        .set_service_rule(
            provider.status().await.node.node_id,
            service,
            previous,
            ServiceRule {
                allowed: peers.into_iter().collect(),
                ..Default::default()
            },
        )
        .await
}

pub async fn allow_forward_target(
    provider: &NativeClient,
    protocol: Protocol,
    target: SocketAddr,
    peer: VerifyingKey,
) -> Result<(), ClientError> {
    let mut whitelist = provider.serve_whitelist();
    let mut rule = ServeRule::new(
        format!("{protocol:?}/{target}"),
        target.to_string(),
        target,
        protocol.into(),
    );
    rule.enabled = true;
    rule.allowed_peers.insert(peer);
    whitelist.add(rule)?;
    provider.set_serve_whitelist(whitelist).await?;
    Ok(())
}

pub async fn grant_member_forward(
    provider: &NativeClient,
    protocol: Protocol,
    target: SocketAddr,
    peer: VerifyingKey,
) -> Result<Hash, ClientError> {
    let revision = grant_member_service(provider, protocol.service(), [peer]).await?;
    allow_forward_target(provider, protocol, target, peer).await?;
    Ok(revision)
}

pub async fn bind_ipv4_loopback(node: &NativeNetwork, alpns: &[&[u8]]) -> RestrictedEndpoint {
    node.bind_endpoint_with(
        Endpoint::builder(presets::Minimal)
            .alpns(alpns.iter().map(|alpn| alpn.to_vec()).collect())
            .clear_ip_transports()
            .bind_addr((Ipv4Addr::LOCALHOST, 0))
            .unwrap(),
    )
    .await
    .unwrap()
}

pub fn local_direct_resource_config() -> ResourceConfig {
    let mut config = local_custom_resource_config(vec![], true);
    config.disabled_uses = BTreeSet::from([
        ResourceUse::Observation,
        ResourceUse::Lookup,
        ResourceUse::Signaling,
        ResourceUse::DataRelay,
    ]);
    config
}

pub async fn spawn_local_relay_config(allow_direct: bool) -> (Server, String, ResourceConfig) {
    let mut server_config = ServerConfig::default();
    server_config.relay = Some(RelayConfig::new((Ipv4Addr::LOCALHOST, 0)));
    let server = Server::spawn(server_config)
        .await
        .expect("start loopback relay");
    let addr = server
        .http_addr()
        .expect("loopback relay has an HTTP listener");
    let url = format!("http://{addr}/");
    let mut config = local_custom_resource_config(
        vec![Resource {
            url: url.clone(),
            uses: BTreeSet::from([ResourceUse::DataRelay]),
            limitation: "loopback integration test relay".into(),
        }],
        allow_direct,
    );
    config.disabled_uses = BTreeSet::from([
        ResourceUse::Observation,
        ResourceUse::Lookup,
        ResourceUse::Signaling,
    ]);
    (server, url, config)
}

/// Use only the supplied fixture resources, with no default relays or LAN probes.
pub fn local_custom_resource_config(
    resources: Vec<Resource>,
    allow_direct: bool,
) -> ResourceConfig {
    let mut config = ResourceConfig::with_defaults(ResourceTable {
        revision: 2,
        resources: vec![],
    });
    config.replacement = Some(resources);
    config.udp_direct_disabled = !allow_direct;
    config.tcp_direct_disabled = !allow_direct;
    config
}

/// A real three-member contact carrier, with independent IP connections on
/// the outer hop. Test endpoints bind the two adapters before attaching them,
/// so their inner handshake can start with no direct address in the dial.
pub struct MemberSignalingFixture {
    hub: RestrictedEndpoint,
    links: [RestrictedEndpoint; 2],
    forwarder: MemberForwarder,
    pub transports: [Arc<MemberSignalingTransport>; 2],
}

impl MemberSignalingFixture {
    const LINK: &'static [u8] = b"miocube/test-contact-link/1";

    pub async fn new() -> Self {
        let keys = std::array::from_fn::<_, 3, _>(|_| SecretKey::generate());
        let members = keys.each_ref().map(|key| *key.public().as_bytes());
        let gates = keys.each_ref().map(|key| {
            let gate = AdmissionGate::new(
                key.public(),
                AdmissionScope::new([41; 32], 0),
                Some(AdmissionSecret::from_saved([42; 32])),
            );
            gate.update_authorization(members, []);
            gate.register_protocol(Self::LINK, ProtocolScope::Member);
            gate
        });
        let [left, right, hub_key] = keys;
        let [left_gate, right_gate, hub_gate] = gates;
        let hub = Self::bind(&hub_gate, hub_key).await;
        let transports = [left_gate.clone(), right_gate.clone()]
            .map(|gate| Arc::new(MemberSignalingTransport::new(hub.id(), gate)));
        let links = [
            Self::bind(&left_gate, left).await,
            Self::bind(&right_gate, right).await,
        ];
        Self {
            hub,
            links,
            forwarder: MemberForwarder::new(hub_gate),
            transports,
        }
    }

    async fn bind(gate: &AdmissionGate, key: SecretKey) -> RestrictedEndpoint {
        gate.configure(
            Endpoint::builder(presets::Minimal)
                .secret_key(key)
                .alpns(vec![Self::LINK.to_vec()])
                .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
                .clear_ip_transports()
                .bind_addr((Ipv4Addr::LOCALHOST, 0))
                .unwrap(),
        )
        .bind()
        .await
        .unwrap()
    }

    pub async fn attach(&self) -> Vec<SignalingLease> {
        let address = self.hub.addr();
        let target = EndpointAddr::new(address.id).with_ip_addr(
            *address
                .ip_addrs()
                .find(|addr| addr.ip().is_loopback())
                .unwrap(),
        );
        let mut leases = Vec::new();
        for (link, transport) in self.links.iter().zip(&self.transports) {
            let (client, server) = tokio::time::timeout(Duration::from_secs(8), async {
                tokio::join!(link.connect(target.clone(), Self::LINK), async {
                    self.hub.accept().await.unwrap().await
                })
            })
            .await
            .expect("bounded outer member connection");
            let (client, server) = (client.unwrap(), server.unwrap());
            let lifetime = Duration::from_secs(60);
            let (client, server) = tokio::join!(
                transport.attach(&client, lifetime),
                self.forwarder.accept_link(&server, lifetime),
            );
            leases.extend([client.unwrap(), server.unwrap()]);
        }
        assert_eq!(self.forwarder.active_links(), 2);
        leases
    }

    pub async fn close(self, mut leases: Vec<SignalingLease>) {
        for lease in &mut leases {
            lease.close().await;
        }
        assert_eq!(self.forwarder.active_links(), 0);
        assert!(
            self.transports
                .iter()
                .all(|transport| transport.address().is_err())
        );
        let [left, right] = self.links;
        tokio::join!(left.close(), right.close(), self.hub.close());
    }
}

pub async fn wait_for_maintenance(
    node: &miocube_native::network_maintenance::MaintainedNetwork,
    ready: impl FnMut(&miocube_native::network_maintenance::MaintenanceStatus) -> bool,
) -> miocube_native::network_maintenance::MaintenanceStatus {
    let mut updates = node.watch_maintenance();
    let status = tokio::time::timeout(Duration::from_secs(30), updates.wait_for(ready))
        .await
        .unwrap_or_else(|_| {
            panic!(
                "maintenance did not converge: {:?}",
                node.maintenance_status()
            )
        })
        .expect("maintenance owner stopped while waiting");
    status.clone()
}

pub fn run_with_large_stack<F, Fut, T>(name: &str, fut_fn: F) -> T
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = T> + 'static,
    T: Send + 'static,
{
    const STACK_SIZE: usize = 8 * 1024 * 1024;
    std::thread::Builder::new()
        .name(name.to_owned())
        .stack_size(STACK_SIZE)
        .spawn(move || {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_stack_size(STACK_SIZE)
                .enable_all()
                .build()
                .expect("build integration test runtime")
                .block_on(fut_fn())
        })
        .expect("spawn large-stack integration test thread")
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

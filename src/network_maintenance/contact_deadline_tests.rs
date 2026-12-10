use super::*;
use crate::{
    daily_management::ManagementAction, manual_admission::ManualExchange,
    member_contacts::MemberContacts, resources::LanDiscovery,
};
use iroh::{
    TransportAddr,
    endpoint::{BeforeConnectOutcome, EndpointHooks},
};
use std::{io, path::Path, sync::Mutex, thread::JoinHandle};

fn configure(node: &NativeNetwork, standby: usize, timeout_ms: u64) {
    let mut config = node.resource_configuration().unwrap();
    config.replacement = Some(Vec::new());
    config.tcp_direct_disabled = true;
    config.member_data_relay_disabled = true;
    config.lan_discovery = LanDiscovery::Disabled;
    config.maintenance.contact_timeout_ms = timeout_ms;
    config.maintenance.standby_member_limit = Some(standby);
    node.save_resource_configuration(&config).unwrap();
}

#[tokio::test]
async fn public_member_contact_bounds_cache_wait_and_revocation() {
    let directory = tempfile::tempdir().unwrap();
    let mut node = NativeNetwork::create(directory.path().join("node"))
        .await
        .unwrap();
    let peer = p2panda_core::SigningKey::generate().verifying_key();
    let local = *node.status().node_id.as_bytes();
    let mut management = node.begin_management_session();
    node.manage(&mut management, ManagementAction::AddMember(peer))
        .await
        .unwrap();
    let gate = node.admission_gate().clone();
    configure(&node, 0, 100);
    let node = node.maintain_network(Ipv4Addr::LOCALHOST).await.unwrap();
    let _activity = node.business_activity();
    let contacts = node.resources.member_contacts.as_ref().unwrap();
    let target = EndpointAddr::new(EndpointId::from_bytes(peer.as_bytes()).unwrap());
    let writer = contacts.hold_writer();
    let started = std::time::Instant::now();
    let result = node.connect_member(target.clone()).await;
    let elapsed = started.elapsed();
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
    writer.join().unwrap();
    assert!(elapsed < Duration::from_millis(250), "{elapsed:?}");

    let writer = contacts.hold_writer();
    let revoked = *peer.as_bytes();
    let revoke = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        gate.update_authorization([local], [revoked]);
    });
    let started = std::time::Instant::now();
    let result = node.connect_member(target).await;
    let elapsed = started.elapsed();
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    revoke.await.unwrap();
    writer.join().unwrap();
    assert!(elapsed < Duration::from_millis(250), "{elapsed:?}");
    println!("public member cache wait: deadline=100ms writer=400ms revocation={elapsed:?}");
    node.close().await;
}

// Start the writer only after candidate lookup, at the real dial hook.
// Slow contact-cache persistence must not time out an already qualified session.
#[derive(Clone, Default)]
struct DialWriter(Arc<Mutex<(Option<Arc<MemberContacts>>, Option<JoinHandle<()>>)>>);
impl std::fmt::Debug for DialWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DialWriter")
    }
}
impl EndpointHooks for DialWriter {
    async fn before_connect(&self, _: &EndpointAddr, alpn: &[u8]) -> BeforeConnectOutcome {
        if alpn != crate::native_network::FUSED_MEMBER_ALPN {
            return BeforeConnectOutcome::Accept;
        }
        let mut state = self.0.lock().unwrap();
        if let Some(contacts) = state.0.take() {
            state.1 = Some(contacts.hold_writer_for(Duration::from_millis(1500)));
        }
        BeforeConnectOutcome::Accept
    }
}

async fn join(admin: &mut NativeNetwork, path: &Path) -> NativeNetwork {
    let mut node = NativeNetwork::join(path, admin.manual_invitation().unwrap())
        .await
        .unwrap();
    let ae = admin.bind_endpoint(Ipv4Addr::LOCALHOST).await.unwrap();
    let ne = node.bind_endpoint(Ipv4Addr::LOCALHOST).await.unwrap();
    let target =
        EndpointAddr::new(ae.id()).with_addrs(ae.addr().ip_addrs().copied().map(TransportAddr::Ip));
    let (client, server) = tokio::join!(
        ne.connect_control(target, crate::admission_gate::ADMISSION_REQUEST_ALPN),
        async { ae.accept().await.unwrap().accept_control().unwrap().await },
    );
    let (client, server) = (Arc::new(client.unwrap()), Arc::new(server.unwrap()));
    let (request, served) = tokio::join!(
        node.request_manual_admission(&client),
        admin.serve_manual_admission(&server),
    );
    assert!(matches!(request.unwrap(), ManualExchange::AwaitingApproval));
    served.unwrap();
    let request = admin.manual_requests().await.unwrap().pop().unwrap();
    admin.approve_manual_admission(&request).await.unwrap();
    let receiver = async {
        let ManualExchange::Materials(material) =
            node.request_manual_admission(&client).await.unwrap()
        else {
            panic!("approved admission materials");
        };
        node.complete_manual_admission(material).await.unwrap();
    };
    let (_, served) = tokio::join!(receiver, admin.serve_manual_admission(&server));
    served.unwrap();
    tokio::join!(ne.close(), ae.close());
    node
}

#[tokio::test]
async fn public_member_observation_timeout_keeps_session_and_published_contacts() {
    let directory = tempfile::tempdir().unwrap();
    let mut provider = NativeNetwork::create(directory.path().join("provider"))
        .await
        .unwrap();
    let consumer = join(&mut provider, &directory.path().join("consumer")).await;
    // Leave time for real management authentication before the observation wait.
    configure(&provider, 1, 1000);
    configure(&consumer, 1, 1000);
    let provider = provider
        .maintain_application_network(Ipv4Addr::LOCALHOST, |b| b)
        .await
        .unwrap();
    let _provider_activity = provider.business_activity();
    let hook = DialWriter::default();
    let consumer = consumer
        .maintain_application_network(Ipv4Addr::LOCALHOST, |b| b.hooks(hook.clone()))
        .await
        .unwrap();
    let _consumer_activity = consumer.business_activity();
    let contacts = consumer.resources.member_contacts.as_ref().unwrap().clone();
    hook.0.lock().unwrap().0 = Some(contacts.clone());
    let target = EndpointAddr::new(provider.endpoint().id())
        .with_addrs(provider.addr().ip_addrs().copied().map(TransportAddr::Ip));
    let started = std::time::Instant::now();
    let (result, incoming) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(
            consumer.connect_member(target.clone()),
            provider.accept_member()
        )
    })
    .await
    .expect("the actual member dial establishes a session before observation waits");
    let elapsed = started.elapsed();
    let incoming = incoming.unwrap().unwrap();
    let connected = result.expect(
        "slow contact-cache write must not time out an already qualified cold member dial",
    );
    assert!(
        elapsed < Duration::from_millis(1000),
        "qualified member session should deliver without waiting for contact persistence: {elapsed:?}"
    );
    let writer = hook
        .0
        .lock()
        .unwrap()
        .1
        .take()
        .expect("real dial entered the writer fixture");
    // Reuse remains available while background contact persistence is queued; no second dial or socket owner.
    let reused = consumer.connect_member(target.clone()).await.unwrap();
    let id = connected.stable_id();
    assert_eq!(reused.stable_id(), id);
    assert!(incoming.close_reason().is_none());
    writer.join().unwrap();
    let file = directory.path().join("consumer/member.contacts.json");
    let published = tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if let Ok(bytes) = std::fs::read(&file) {
                break bytes;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the observation dispatched before timeout still publishes its contact");
    let saved: serde_json::Value = serde_json::from_slice(&published).unwrap();
    assert!(
        saved
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["id"] == serde_json::to_value(target.id).unwrap())
    );
    let writer = contacts.hold_writer();
    let reused = consumer.connect_member(target).await.unwrap();
    assert_eq!(reused.stable_id(), id);
    let (out, received) = tokio::join!(reused.open_bi(), incoming.accept_bi());
    let (mut out, mut received) = (out.unwrap(), received.unwrap());
    out.streams().0.write_all(b"same member").await.unwrap();
    let mut bytes = [0; 11];
    received.streams().1.read_exact(&mut bytes).await.unwrap();
    assert_eq!(&bytes, b"same member");
    writer.join().unwrap();
    let retained: serde_json::Value =
        serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
    assert!(
        saved
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| retained
                .as_array()
                .unwrap()
                .iter()
                .any(|current| current["id"] == entry["id"]
                    && entry["routes"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .all(|route| current["routes"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|current| current["address"] == route["address"]))))
    );
    println!(
        "public member observation: deadline=1000ms writer=1500ms elapsed={elapsed:?} stable_id={id}"
    );
    tokio::join!(consumer.close(), provider.close());
}

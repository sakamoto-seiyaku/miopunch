//! Public startup recovery with independent durable identities and owned relay contacts.
#[path = "../support/native_connections.rs"]
mod native_connections;

use super::{create_local_node, join_local_node};
use crate::common::{spawn_local_relay_config, wait_for_maintenance};
use iroh::{
    EndpointAddr,
    endpoint::{ControlConnection, RestrictedEndpoint},
};
use miopunch_native_probe::{
    admission_gate::{ADMISSION_REQUEST_ALPN, ProtocolScope},
    manual_admission::ManualExchange,
    native_network::NativeNetwork,
    network_maintenance::{MaintainedNetwork, MaintenanceState},
    network_recovery::RECOVERY_REPLICA_ALPN,
    resources::{ResourceConfig, ResourceUse},
};
use std::{net::Ipv4Addr, sync::Arc, time::Duration};

const BUSINESS: &[u8] = b"miopunch/recovery-business/1";

async fn accept_recovery(endpoint: &RestrictedEndpoint) -> Arc<ControlConnection> {
    let incoming = endpoint.accept().await.unwrap().accept_control().unwrap();
    Arc::new(incoming.await.unwrap())
}

async fn join(c: &mut NativeNetwork, path: &std::path::Path) -> NativeNetwork {
    let mut node = join_local_node(path, c.manual_invitation().unwrap()).await;
    let ce = c.bind_endpoint(Ipv4Addr::LOCALHOST).await.unwrap();
    let ne = node.bind_endpoint(Ipv4Addr::LOCALHOST).await.unwrap();
    let (client, server) = native_connections::control_pair(&ne, &ce, ADMISSION_REQUEST_ALPN).await;
    let (request, served) = tokio::join!(
        node.request_manual_admission(&client),
        c.serve_manual_admission(&server)
    );
    assert!(matches!(request.unwrap(), ManualExchange::AwaitingApproval));
    served.unwrap();
    let request = c.manual_requests().await.unwrap().pop().unwrap();
    c.approve_manual_admission(&request).await.unwrap();
    let receiver = async {
        let ManualExchange::Materials(material) =
            node.request_manual_admission(&client).await.unwrap()
        else {
            panic!("approval")
        };
        node.complete_manual_admission(material).await.unwrap();
    };
    let (_, served) = tokio::join!(receiver, c.serve_manual_admission(&server));
    served.unwrap();
    client.close(0u32.into(), b"done");
    server.close(0u32.into(), b"done");
    ne.close().await;
    ce.close().await;
    node
}

fn configure(nodes: &[&NativeNetwork], config: &ResourceConfig) {
    for node in nodes {
        node.save_resource_configuration(config).unwrap();
        node.admission_gate()
            .register_protocol(BUSINESS, ProtocolScope::Member);
    }
}

async fn start(node: NativeNetwork) -> MaintainedNetwork {
    node.maintain_network_with_endpoint(Ipv4Addr::LOCALHOST, |builder| builder, |router| router)
        .await
        .unwrap()
}

async fn recovered(node: &MaintainedNetwork, source: iroh::EndpointId) {
    wait_for_maintenance(node, |status| {
        status
            .last_sync
            .as_ref()
            .is_some_and(|sync| sync.source == source && sync.complete())
    })
    .await;
}

async fn waiting(node: &MaintainedNetwork, attempts: u64) {
    let status = wait_for_maintenance(node, |status| {
        status.state == MaintenanceState::TemporarilyUnreachable
            && status.contact_attempts >= attempts
    })
    .await;
    assert!(
        status.last_sync.is_none(),
        "no history should have been fetched"
    );
    assert!(status.neighbors.is_empty());
    assert_eq!(status.contact_attempts, attempts);
}

async fn stale_pair(dir: &std::path::Path) -> (NativeNetwork, NativeNetwork) {
    let mut b = create_local_node(dir.join("b")).await;
    join(&mut b, &dir.join("a")).await.close().await;
    let c = join(&mut b, &dir.join("c")).await;
    b.close().await;
    let a = NativeNetwork::open(dir.join("a")).await.unwrap();
    assert!(
        !a.status()
            .members
            .iter()
            .any(|(id, _)| *id == c.status().node_id)
    );
    (a, c)
}

async fn relay_hint(endpoint: &RestrictedEndpoint, url: &str) -> EndpointAddr {
    tokio::time::timeout(Duration::from_secs(8), endpoint.online())
        .await
        .expect("source registered at the owned relay");
    let url = url.parse().unwrap();
    assert!(
        endpoint
            .addr()
            .relay_urls()
            .any(|candidate| candidate == &url)
    );
    EndpointAddr::new(endpoint.id()).with_relay_url(url)
}

async fn recovery_hint(endpoint: &RestrictedEndpoint, url: &str) -> EndpointAddr {
    let udp = endpoint
        .bound_sockets()
        .into_iter()
        .find(|addr| addr.is_ipv4() && addr.ip().is_loopback())
        .expect("recovery provider has a loopback UDP socket");
    relay_hint(endpoint, url).await.with_ip_addr(udp)
}

#[tokio::test]
async fn old_member_recovers_from_the_only_online_unknown_member_at_startup() {
    let dir = tempfile::tempdir().unwrap();
    let (a, c) = stale_pair(dir.path()).await;
    let (relay, url, config) = spawn_local_relay_config(true).await;
    configure(&[&a, &c], &config);
    let a_gate = a.admission_gate();
    let a = start(a).await;
    let ce = c
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    ce.endpoint()
        .set_alpns(vec![RECOVERY_REPLICA_ALPN.to_vec(), BUSINESS.to_vec()]);
    let hint = recovery_hint(ce.endpoint(), &url).await;
    a.offer_contact(hint).await.unwrap();
    let serving = async {
        let connection = accept_recovery(ce.endpoint()).await;
        assert!(
            c.admission_gate()
                .allows(&connection, ProtocolScope::Bootstrap)
        );
        assert!(
            !c.admission_gate()
                .allows(&connection, ProtocolScope::Member)
        );
        c.serve_network_recovery(&ce, &connection).await.unwrap();
    };
    tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(recovered(&a, ce.endpoint().id()), serving);
    })
    .await
    .unwrap();
    let c_id = c.status().node_id;
    assert!(a.node_status().members.iter().any(|(id, _)| *id == c_id));

    let ((business, _activity), accepted) = tokio::time::timeout(Duration::from_secs(12), async {
        let (business, accepted) = tokio::join!(
            a.connect(EndpointAddr::new(ce.endpoint().id()), BUSINESS),
            async { ce.endpoint().accept().await.unwrap().await }
        );
        (business.unwrap(), accepted.unwrap())
    })
    .await
    .expect("verified contact supports authorized business without a second hint");
    assert!(a_gate.allows(&business, ProtocolScope::Member));
    let exchange = async {
        let mut send = business.open_uni().await.unwrap();
        send.write_all(b"member communication after recovery")
            .await
            .unwrap();
        send.finish().unwrap();
    };
    let receive = async {
        let mut recv = accepted.accept_uni().await.unwrap();
        assert_eq!(
            recv.read_to_end(64).await.unwrap(),
            b"member communication after recovery"
        );
    };
    tokio::time::timeout(Duration::from_secs(8), async {
        tokio::join!(exchange, receive)
    })
    .await
    .unwrap();
    business.close(0u32.into(), b"done");
    accepted.close(0u32.into(), b"done");

    a.close().await;
    ce.close().await;
    c.close().await;
    let reopened = NativeNetwork::open(dir.path().join("a")).await.unwrap();
    assert!(reopened.status().members.iter().any(|(id, _)| *id == c_id));
    reopened.close().await;
    relay.shutdown().await.unwrap();
}

#[tokio::test]
async fn old_secret_with_a_new_identity_keeps_only_bootstrap_scope() {
    let dir = tempfile::tempdir().unwrap();
    let (a, c) = stale_pair(dir.path()).await;
    a.close().await;
    let fresh = p2panda_core::SigningKey::generate();
    std::fs::write(dir.path().join("a/node.key"), fresh.as_bytes()).unwrap();
    let outsider = NativeNetwork::open(dir.path().join("a")).await.unwrap();
    let before = outsider.status();
    let (relay, url, config) = spawn_local_relay_config(true).await;
    configure(&[&outsider, &c], &config);
    let ce = c
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    ce.endpoint()
        .set_alpns(vec![RECOVERY_REPLICA_ALPN.to_vec(), BUSINESS.to_vec()]);
    let outsider = start(outsider).await;
    outsider
        .offer_contact(relay_hint(ce.endpoint(), &url).await)
        .await
        .unwrap();
    let serve = async {
        let incoming = accept_recovery(ce.endpoint()).await;
        let gate = c.admission_gate();
        assert!(gate.allows(&incoming, ProtocolScope::Bootstrap));
        assert!(gate.proof_for(&incoming).is_some());
        assert!(!gate.allows(&incoming, ProtocolScope::Member));
        assert!(c.serve_network_recovery(&ce, &incoming).await.is_err());
    };
    tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(waiting(&outsider, 1), serve);
    })
    .await
    .unwrap();
    assert_eq!(outsider.node_status(), before);
    let (business, incoming) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(outsider.endpoint().connect(ce.addr(), BUSINESS), async {
            ce.endpoint().accept().await.unwrap().await
        })
    })
    .await
    .unwrap();
    assert!(business.is_err() && incoming.is_err());
    outsider.close().await;
    ce.close().await;
    c.close().await;
    relay.shutdown().await.unwrap();
}

#[cfg(feature = "replica-test-hooks")]
#[tokio::test]
async fn missing_causal_dependency_waits_then_recovers_from_the_saved_source() {
    use miopunch_native_probe::offline_replica::REPLICA_ALPN;
    use p2panda_core::Hash;
    let dir = tempfile::tempdir().unwrap();
    let mut b = create_local_node(dir.path().join("b")).await;
    let a = join(&mut b, &dir.path().join("a")).await;
    a.close().await;
    let mut c = join(&mut b, &dir.path().join("c")).await;
    let d = join(&mut b, &dir.path().join("d")).await;
    let missing = Hash::digest(
        b.management_history()
            .await
            .unwrap()
            .last()
            .unwrap()
            .header(),
    );
    d.close().await;
    let e = join(&mut b, &dir.path().join("e")).await;
    let pending = Hash::digest(
        b.management_history()
            .await
            .unwrap()
            .last()
            .unwrap()
            .header(),
    );
    e.close().await;
    for node in [&b, &c] {
        node.admission_gate()
            .register_protocol(REPLICA_ALPN, ProtocolScope::Member);
    }
    let be = b.bind_endpoint(Ipv4Addr::LOCALHOST).await.unwrap();
    be.set_alpns(vec![REPLICA_ALPN.to_vec()]);
    let ce = c.bind_endpoint(Ipv4Addr::LOCALHOST).await.unwrap();
    let (client, server) = native_connections::member_pair(&ce, &be, REPLICA_ALPN).await;
    let (received, served) = tokio::join!(c.sync_replica(&client), b.serve_replica(&server));
    assert!(received.unwrap().complete());
    served.unwrap();
    client.close(0u32.into(), b"seed");
    server.close(0u32.into(), b"seed");
    ce.close().await;
    be.close().await;
    b.close().await;
    let a = NativeNetwork::open(dir.path().join("a")).await.unwrap();
    let (relay, url, config) = spawn_local_relay_config(true).await;
    configure(&[&a, &c], &config);
    let endpoint = c
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    endpoint
        .endpoint()
        .set_alpns(vec![RECOVERY_REPLICA_ALPN.to_vec()]);
    let incomplete: Vec<_> = c
        .management_history()
        .await
        .unwrap()
        .into_iter()
        .filter(|record| Hash::digest(record.header()) != missing)
        .collect();
    let a = start(a).await;
    a.offer_contact(recovery_hint(endpoint.endpoint(), &url).await)
        .await
        .unwrap();
    let serving = async {
        let connection = accept_recovery(endpoint.endpoint()).await;
        c.serve_network_recovery_fixture(&endpoint, &connection, &incomplete)
            .await
            .unwrap();
    };
    let (partial, ()) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(
            wait_for_maintenance(&a, |status| status.state
                == MaintenanceState::WaitingForDependencies),
            serving,
        )
    })
    .await
    .unwrap();
    let partial = partial.last_sync.unwrap();
    assert!(partial.transport_done);
    assert!(!partial.complete());
    let store = miopunch_native_probe::management_store::ManagementStore::open(
        dir.path().join("a/management.sqlite"),
        a.node_status().anchor,
    )
    .await
    .unwrap();
    assert!(store.get_record(pending).await.unwrap().is_none());
    store.close().await;

    // Reuse the same contact and endpoint after the source can supply the missing record.
    let stable_endpoint = a.endpoint().id();
    a.network_changed().await.unwrap();
    let serving = async {
        let connection = accept_recovery(endpoint.endpoint()).await;
        c.serve_network_recovery(&endpoint, &connection)
            .await
            .unwrap();
    };
    tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(recovered(&a, endpoint.endpoint().id()), serving);
    })
    .await
    .unwrap();
    assert_eq!(a.endpoint().id(), stable_endpoint);
    a.close().await;
    endpoint.close().await;
    c.close().await;
    relay.shutdown().await.unwrap();
    let a = NativeNetwork::open(dir.path().join("a")).await.unwrap();
    assert!(a.management_record(missing).await.unwrap().is_some());
    assert!(a.management_record(pending).await.unwrap().is_some());
    a.close().await;
}

#[tokio::test]
async fn no_online_candidate_waits_and_new_contact_recovers_on_the_same_endpoint() {
    let dir = tempfile::tempdir().unwrap();
    let (a, c) = stale_pair(dir.path()).await;
    let (relay, url, config) = spawn_local_relay_config(true).await;
    configure(&[&a, &c], &config);
    let a = start(a).await;
    waiting(&a, 0).await;
    let id = a.endpoint().id();
    let c = start(c).await;
    a.offer_contact(recovery_hint(c.endpoint(), &url).await)
        .await
        .unwrap();
    recovered(&a, c.endpoint().id()).await;
    assert_eq!(id, a.endpoint().id());
    a.close().await;
    c.close().await;
    relay.shutdown().await.unwrap();
}

async fn entry_condition(duplicate_hint: bool) {
    let dir = tempfile::tempdir().unwrap();
    let (a, c) = stale_pair(dir.path()).await;
    let (relay, url, mut config) = spawn_local_relay_config(true).await;
    // A silent identity at a live relay must exhaust the dial budget before
    // maintenance can publish the failed attempt. Fit it inside waiting().
    config.maintenance.contact_timeout_ms = 3_000;
    configure(&[&a, &c], &config);
    let a = start(a).await;
    let c = start(c).await;
    let hint = recovery_hint(c.endpoint(), &url).await;
    if duplicate_hint {
        for _ in 0..3 {
            a.offer_contact(hint.clone()).await.unwrap();
        }
    } else {
        // A registered relay with no session for this identity is a real failed route.
        let unavailable = EndpointAddr::new(iroh::SecretKey::generate().public())
            .with_relay_url(url.parse().unwrap());
        a.offer_contact(unavailable).await.unwrap();
        waiting(&a, 1).await;
        a.offer_contact(hint).await.unwrap();
    }
    recovered(&a, c.endpoint().id()).await;
    let status = a.maintenance_status();
    assert_eq!(status.node.applied_count, c.node_status().applied_count);
    if duplicate_hint {
        assert_eq!(
            status.contact_attempts, 1,
            "identical hints must not restart recovery"
        );
    }
    a.close().await;
    c.close().await;
    relay.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_failed_entry_does_not_prevent_recovery() {
    entry_condition(false).await;
}

#[tokio::test]
async fn duplicate_contact_hints_do_not_prevent_recovery() {
    entry_condition(true).await;
}

#[tokio::test]
async fn a_false_candidate_without_the_network_secret_never_supplies_history() {
    let dir = tempfile::tempdir().unwrap();
    let (a, c) = stale_pair(dir.path()).await;
    let fake = create_local_node(dir.path().join("fake")).await;
    let (relay, url, mut config) = spawn_local_relay_config(true).await;
    // The closed false candidate may be retried alongside the real member.
    // Finish that dial within the test's recovery observation window.
    config.maintenance.contact_timeout_ms = 3_000;
    configure(&[&a, &c, &fake], &config);
    let before = a.status();
    let fake_endpoint = fake
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    fake_endpoint
        .endpoint()
        .set_alpns(vec![RECOVERY_REPLICA_ALPN.to_vec()]);
    let a = start(a).await;
    a.offer_contact(relay_hint(fake_endpoint.endpoint(), &url).await)
        .await
        .unwrap();
    let reject = async {
        let incoming = fake_endpoint.endpoint().accept().await.unwrap();
        assert!(incoming.accept_control().unwrap().await.is_err());
    };
    tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(waiting(&a, 1), reject);
    })
    .await
    .unwrap();
    assert_eq!(a.node_status(), before);
    fake_endpoint.close().await;
    fake.close().await;
    let c = start(c).await;
    a.offer_contact(recovery_hint(c.endpoint(), &url).await)
        .await
        .unwrap();
    recovered(&a, c.endpoint().id()).await;
    a.close().await;
    c.close().await;
    relay.shutdown().await.unwrap();
}

#[tokio::test]
async fn disabling_lookup_requires_an_explicit_contact_even_with_a_shared_relay() {
    let dir = tempfile::tempdir().unwrap();
    let (a, c) = stale_pair(dir.path()).await;
    let (relay, url, mut config) = spawn_local_relay_config(true).await;
    config.disabled_uses.insert(ResourceUse::Lookup);
    config.maintenance.contact_timeout_ms = 3_000;
    configure(&[&a, &c], &config);
    let a = start(a).await;
    let c = start(c).await;
    relay_hint(a.endpoint(), &url).await;
    waiting(&a, 0).await;
    let relay_only = relay_hint(c.endpoint(), &url).await;
    a.offer_contact(relay_only).await.unwrap();
    waiting(&a, 1).await;
    a.offer_contact(recovery_hint(c.endpoint(), &url).await)
        .await
        .unwrap();
    recovered(&a, c.endpoint().id()).await;
    a.close().await;
    c.close().await;
    relay.shutdown().await.unwrap();
}

#[tokio::test]
async fn missing_admission_material_cannot_start_network_history_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let b = create_local_node(dir.path().join("b")).await;
    let pending_path = dir.path().join("pending");
    let pending = join_local_node(&pending_path, b.manual_invitation().unwrap()).await;
    let (relay, url, config) = spawn_local_relay_config(true).await;
    configure(&[&pending, &b], &config);
    let pending = start(pending).await;
    let b = start(b).await;
    pending
        .offer_contact(relay_hint(b.endpoint(), &url).await)
        .await
        .unwrap();
    waiting(&pending, 1).await;
    pending.close().await;
    b.close().await;
    relay.shutdown().await.unwrap();
    let pending = NativeNetwork::open(pending_path).await.unwrap();
    assert!(pending.management_history().await.unwrap().is_empty());
    pending.close().await;
}

#[tokio::test]
async fn another_network_on_the_same_entry_is_never_a_recovery_source() {
    let dir = tempfile::tempdir().unwrap();
    let a = create_local_node(dir.path().join("a")).await;
    let c = create_local_node(dir.path().join("c")).await;
    let before = a.status();
    let (relay, url, config) = spawn_local_relay_config(true).await;
    configure(&[&a, &c], &config);
    let a = start(a).await;
    let c = start(c).await;
    a.offer_contact(relay_hint(c.endpoint(), &url).await)
        .await
        .unwrap();
    waiting(&a, 1).await;
    assert_eq!(a.node_status(), before);
    a.close().await;
    c.close().await;
    relay.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_mismatched_saved_generation_does_not_fetch_current_member_history() {
    use miopunch_native_probe::{
        admission_proof::{AdmissionScope, AdmissionSecret},
        management_store::ManagementStore,
    };
    let dir = tempfile::tempdir().unwrap();
    let mut b = create_local_node(dir.path().join("b")).await;
    let a = join(&mut b, &dir.path().join("a")).await;
    let anchor = a.status().anchor;
    a.close().await;
    let c = join(&mut b, &dir.path().join("c")).await;
    b.close().await;
    // Explicit persisted fault: this device labels its old secret as a different
    // generation. The online network remains generation zero.
    let path = dir.path().join("a/admission.material");
    let mut material = std::fs::read(&path).unwrap();
    material[..8].copy_from_slice(&1u64.to_be_bytes());
    std::fs::write(path, &material).unwrap();
    let mut store = ManagementStore::open(dir.path().join("a/management.sqlite"), anchor)
        .await
        .unwrap();
    store
        .set_current_admission(
            &AdmissionScope::new(*anchor.root.as_bytes(), 1),
            &AdmissionSecret::from_saved(material[8..].try_into().unwrap()),
        )
        .await
        .unwrap();
    store.close().await;
    let a = NativeNetwork::open(dir.path().join("a")).await.unwrap();
    let before = a.status();
    let (relay, url, config) = spawn_local_relay_config(true).await;
    configure(&[&a, &c], &config);
    let a = start(a).await;
    let c = start(c).await;
    a.offer_contact(relay_hint(c.endpoint(), &url).await)
        .await
        .unwrap();
    waiting(&a, 1).await;
    assert_eq!(a.node_status(), before);
    a.close().await;
    c.close().await;
    relay.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_known_revoked_candidate_is_rejected_before_any_history_request() {
    use miopunch_native_probe::management_auth::ManagementExtension;
    use p2panda_auth::{
        GroupsExtensionArgs,
        group::{GroupAction, GroupMember},
    };
    use p2panda_core::{Hash, Header, SigningKey};
    let dir = tempfile::tempdir().unwrap();
    let mut b = create_local_node(dir.path().join("b")).await;
    let mut a = join(&mut b, &dir.path().join("a")).await;
    let c = join(&mut b, &dir.path().join("c")).await;
    let history = b.management_history().await.unwrap();
    for record in &history {
        a.ingest_management_record(record.header(), record.body())
            .await
            .unwrap();
    }
    let key = SigningKey::from_bytes(
        &std::fs::read(dir.path().join("b/node.key"))
            .unwrap()
            .try_into()
            .unwrap(),
    );
    let removal = Header::<ManagementExtension>::builder()
        .build(
            &key,
            ManagementExtension {
                version: 1,
                log_id: rand::random(),
                group: GroupsExtensionArgs {
                    group_id: b.status().anchor.root,
                    action: GroupAction::Remove {
                        member: GroupMember::Individual(c.status().node_id),
                    },
                    dependencies: vec![Hash::digest(history.last().unwrap().header())],
                },
            },
        )
        .encode();
    a.ingest_management_record(&removal, None).await.unwrap();
    b.close().await;
    let (relay, url, config) = spawn_local_relay_config(true).await;
    configure(&[&a, &c], &config);
    let ce = c
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    ce.endpoint()
        .set_alpns(vec![RECOVERY_REPLICA_ALPN.to_vec()]);
    let before = a.status();
    let a = start(a).await;
    a.offer_contact(relay_hint(ce.endpoint(), &url).await)
        .await
        .unwrap();
    let no_connection = async {
        assert!(
            tokio::time::timeout(Duration::from_secs(2), ce.endpoint().accept())
                .await
                .is_err(),
            "a known revoked candidate must not receive a recovery handshake",
        );
    };
    tokio::join!(waiting(&a, 1), no_connection);
    assert_eq!(a.node_status(), before);
    a.close().await;
    ce.close().await;
    c.close().await;
    relay.shutdown().await.unwrap();
}

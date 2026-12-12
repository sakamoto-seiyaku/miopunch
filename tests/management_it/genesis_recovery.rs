use std::net::{Ipv4Addr, SocketAddr};

use iroh::endpoint::{
    AdmissionOutcome, ControlConfirmation, ControlConnection, ControlMessageFormat,
    EndpointAdmission, RestrictedEndpoint, presets,
};
use iroh::{Endpoint, EndpointAddr};
use miocube_native::admission_proof::{AdmissionScope, AdmissionSecret};
use miocube_native::daily_management::ManagementAction;
use miocube_native::genesis_recovery::{
    GenesisCredential, RECOVERY_ALPN, recover_control_client, serve_control_recovery,
};
use miocube_native::management_auth::{ManagementAuth, NetworkAnchor, fixtures};
use miocube_native::management_store::{ManagementRecord, ManagementStore};
use p2panda_auth::Access;
use p2panda_core::{Hash, SigningKey};

fn initial_records(
    root: &SigningKey,
    admin: &SigningKey,
    member: &SigningKey,
    log: u8,
) -> (NetworkAnchor, ManagementRecord, ManagementRecord) {
    let (anchor, create) = fixtures::create(root, admin.verifying_key(), [log; 16], None);
    let mut auth = ManagementAuth::new(anchor);
    auth.accept(create.header()).unwrap();
    let add = fixtures::author(
        &auth,
        admin,
        ManagementAction::AddMember(member.verifying_key()),
        None,
        [log + 1; 16],
        None,
    );
    (anchor, create, add)
}

async fn pair(
    server_key: &SigningKey,
    client_key: &SigningKey,
) -> (
    RestrictedEndpoint,
    RestrictedEndpoint,
    ControlConnection,
    ControlConnection,
) {
    let server = Endpoint::builder(presets::Minimal)
        .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
        .secret_key(iroh::SecretKey::from_bytes(server_key.as_bytes()))
        .alpns(vec![RECOVERY_ALPN.to_vec()])
        .bind_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .unwrap()
        .restricted_application(RecoveryControl)
        .bind()
        .await
        .unwrap();
    let client = Endpoint::builder(presets::Minimal)
        .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
        .secret_key(iroh::SecretKey::from_bytes(client_key.as_bytes()))
        .bind_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .unwrap()
        .restricted_application(RecoveryControl)
        .bind()
        .await
        .unwrap();
    let addr = server.addr();
    let target = EndpointAddr::new(server.id())
        .with_addrs(addr.ip_addrs().copied().map(iroh_base::TransportAddr::Ip));
    let (out, incoming) = tokio::join!(client.connect_control(target, RECOVERY_ALPN), async {
        server
            .accept()
            .await
            .unwrap()
            .accept_control()
            .unwrap()
            .await
            .unwrap()
    });
    (client, server, out.unwrap(), incoming)
}

async fn prepared_member() -> (
    tempfile::TempDir,
    SigningKey,
    SigningKey,
    SigningKey,
    NetworkAnchor,
    ManagementStore,
) {
    let root = SigningKey::generate();
    let old_admin = SigningKey::generate();
    let ordinary = SigningKey::generate();
    let (anchor, create, add_ordinary) = initial_records(&root, &old_admin, &ordinary, 1);
    let path = tempfile::tempdir().unwrap();
    let mut store = ManagementStore::open(path.path().join("member.db"), anchor)
        .await
        .unwrap();
    store.ingest(&create).await.unwrap();
    store.ingest(&add_ordinary).await.unwrap();
    assert_eq!(store.apply_ready().await.unwrap(), 2);
    (path, root, old_admin, ordinary, anchor, store)
}

#[tokio::test]
async fn recovery_delivers_originals_larger_than_one_history_frame() {
    let (_dir, root, admin, ordinary, anchor, mut store) = prepared_member().await;
    let mut auth = fixtures::replay(anchor, &store.applied_records().await.unwrap());
    for value in 0..3 {
        let body = vec![value; 6 * 1024 * 1024];
        let original = fixtures::author(
            &auth,
            &admin,
            ManagementAction::AddMember(SigningKey::generate().verifying_key()),
            None,
            [value + 3; 16],
            Some(&body),
        );
        auth.accept_record(original.header(), original.body())
            .unwrap();
        store.ingest(&original).await.unwrap();
        store.apply_ready().await.unwrap();
    }
    let originals = store.applied_records().await.unwrap();
    let credential = GenesisCredential::from_saved(*root.as_bytes(), anchor.genesis);
    let (ce, se, client, server) = pair(&ordinary, &SigningKey::generate()).await;
    let scope = AdmissionScope::new(*anchor.root.as_bytes(), 7);
    let secret = AdmissionSecret::generate();
    let (got, served) = tokio::join!(
        recover_control_client(&client, &credential, se.id()),
        serve_control_recovery(&server, &mut store, &scope, &secret)
    );
    let got = got.unwrap();
    assert_eq!(got.grant_id, served.unwrap());
    assert_eq!(got.records[..originals.len()], originals);
    assert_eq!(got.scope, scope);
    assert_eq!(got.secret.saved_bytes(), secret.saved_bytes());
    ce.close().await;
    se.close().await;
    store.close().await;
}

#[tokio::test]
async fn pinned_root_credential_recovers_from_ordinary_member_without_secret_or_old_admin() {
    let (path, root, old_admin, ordinary, anchor, mut server_store) = prepared_member().await;
    let credential = GenesisCredential::from_saved(*root.as_bytes(), anchor.genesis);
    let recovering = SigningKey::generate();
    let secret = AdmissionSecret::generate();
    let scope = AdmissionScope::new(*anchor.root.as_bytes(), 3);
    let (client_endpoint, server_endpoint, client, server) = pair(&ordinary, &recovering).await;
    let (recovered, served) = tokio::join!(
        recover_control_client(&client, &credential, server_endpoint.id()),
        serve_control_recovery(&server, &mut server_store, &scope, &secret)
    );
    assert!(served.is_ok(), "server: {served:?}, client: {recovered:?}");
    let recovered = recovered.unwrap();
    assert_eq!(recovered.anchor, anchor);
    assert_eq!(recovered.secret.saved_bytes(), secret.saved_bytes());
    assert_eq!(recovered.scope, scope);
    assert_eq!(recovered.grant_id, served.unwrap());
    let view = ManagementAuth::replay_records(
        anchor,
        &recovered
            .records
            .iter()
            .map(|record| {
                (
                    record.header().to_vec(),
                    record.body().map(|body| body.to_vec()),
                )
            })
            .collect::<Vec<_>>(),
    )
    .unwrap();
    assert!(
        view.nodes()
            .contains(&(old_admin.verifying_key(), Access::manage()))
    );
    assert!(
        view.nodes()
            .contains(&(ordinary.verifying_key(), Access::read()))
    );
    assert!(
        view.nodes()
            .contains(&(recovering.verifying_key(), Access::manage()))
    );
    assert!(
        server_store
            .nodes()
            .contains(&(old_admin.verifying_key(), Access::manage()))
    );
    assert!(
        server_store
            .nodes()
            .contains(&(recovering.verifying_key(), Access::manage()))
    );
    let mut client_store = ManagementStore::open(path.path().join("recovered.db"), anchor)
        .await
        .unwrap();
    for record in &recovered.records {
        client_store.ingest(record).await.unwrap();
    }
    assert_eq!(client_store.apply_ready().await.unwrap(), 3);
    client_store.close().await;
    let reopened = ManagementStore::open(path.path().join("recovered.db"), anchor)
        .await
        .unwrap();
    assert!(
        reopened
            .nodes()
            .contains(&(recovering.verifying_key(), Access::manage()))
    );
    assert!(
        reopened
            .nodes()
            .contains(&(old_admin.verifying_key(), Access::manage()))
    );
    assert_eq!(reopened.applied_records().await.unwrap(), recovered.records);
    client_endpoint.close().await;
    server_endpoint.close().await;
}

fn proof_signature(
    root: &SigningKey,
    connection: &ControlConnection,
    claimed_anchor: NetworkAnchor,
    recovering: iroh_base::EndpointId,
    contact: iroh_base::EndpointId,
) -> [u8; 64] {
    let mut binding = [0; 32];
    connection
        .export_keying_material(&mut binding, b"EXPORTER-Channel-Binding", b"")
        .unwrap();
    let mut statement = b"miocube/genesis-recovery/v1\0".to_vec();
    statement.extend_from_slice(claimed_anchor.root.as_bytes());
    statement.extend_from_slice(claimed_anchor.genesis.as_bytes());
    statement.extend_from_slice(recovering.as_bytes());
    statement.extend_from_slice(contact.as_bytes());
    statement.extend_from_slice(&binding);
    root.sign(&statement).to_bytes()
}

async fn rejected_proof(
    signature: [u8; 64],
    _server_endpoint: &RestrictedEndpoint,
    client: &ControlConnection,
    server: &ControlConnection,
    store: &mut ManagementStore,
    scope: &AdmissionScope,
    secret: &AdmissionSecret,
) {
    let (sent, served) = tokio::join!(
        async {
            let exchange = client.open_control_exchange().await.unwrap();
            exchange
                .send_message(ControlMessageFormat::Fixed { length: 64 }, &signature)
                .await
                .unwrap();
            exchange
                .recv_message(ControlMessageFormat::Fixed { length: 1 })
                .await
        },
        serve_control_recovery(server, store, scope, secret)
    );
    assert!(sent.is_err(), "history was disclosed before proof");
    assert!(served.is_err(), "invalid root proof was accepted");
    assert_eq!(store.applied_count(), 2);
}

#[tokio::test]
async fn wrong_root_network_target_and_replayed_connection_get_no_material() {
    let (_path, root, _old_admin, ordinary, anchor, mut store) = prepared_member().await;
    let recovering = SigningKey::generate();
    let secret = AdmissionSecret::generate();
    let scope = AdmissionScope::new(*anchor.root.as_bytes(), 3);

    let (old_client_endpoint, old_server_endpoint, old_client, _old_server) =
        pair(&ordinary, &recovering).await;
    let old_signature = proof_signature(
        &root,
        &old_client,
        anchor,
        old_client_endpoint.id(),
        old_server_endpoint.id(),
    );
    old_client_endpoint.close().await;
    old_server_endpoint.close().await;

    for case in 0..4 {
        let (client_endpoint, server_endpoint, client, server) = pair(&ordinary, &recovering).await;
        let signature = match case {
            0 => proof_signature(
                &SigningKey::generate(),
                &client,
                anchor,
                client_endpoint.id(),
                server_endpoint.id(),
            ),
            1 => proof_signature(
                &root,
                &client,
                NetworkAnchor {
                    genesis: Hash::digest(b"different signed Create"),
                    ..anchor
                },
                client_endpoint.id(),
                server_endpoint.id(),
            ),
            2 => proof_signature(
                &root,
                &client,
                anchor,
                client_endpoint.id(),
                client_endpoint.id(),
            ),
            _ => old_signature,
        };
        rejected_proof(
            signature,
            &server_endpoint,
            &client,
            &server,
            &mut store,
            &scope,
            &secret,
        )
        .await;
        client_endpoint.close().await;
        server_endpoint.close().await;
    }
}

#[tokio::test]
async fn wrong_saved_create_hash_cannot_start_recovery() {
    let (_path, root, old_admin, ordinary, anchor, mut store) = prepared_member().await;
    let wrong =
        GenesisCredential::from_saved(*root.as_bytes(), Hash::digest(b"different signed Create"));
    let recovering = SigningKey::generate();
    let secret = AdmissionSecret::generate();
    let scope = AdmissionScope::new(*anchor.root.as_bytes(), 3);
    let (client_endpoint, server_endpoint, client, server) = pair(&ordinary, &recovering).await;
    let (recovered, served) = tokio::join!(
        recover_control_client(&client, &wrong, server_endpoint.id()),
        serve_control_recovery(&server, &mut store, &scope, &secret),
    );
    assert!(recovered.is_err());
    assert!(served.is_err());
    assert_eq!(store.applied_count(), 2);
    assert!(
        store
            .nodes()
            .contains(&(old_admin.verifying_key(), Access::manage()))
    );
    assert!(
        !store
            .nodes()
            .iter()
            .any(|(node, _)| *node == recovering.verifying_key())
    );
    client_endpoint.close().await;
    server_endpoint.close().await;
}

#[tokio::test]
async fn same_root_alternate_create_cannot_replace_saved_network_history() {
    let (_old_path, root, _old_admin, ordinary, original_anchor, _original_store) =
        prepared_member().await;
    let alternate_admin = SigningKey::generate();
    let (alternate_anchor, alternate_create, add_ordinary) =
        initial_records(&root, &alternate_admin, &ordinary, 7);
    assert_ne!(alternate_anchor.genesis, original_anchor.genesis);
    let path = tempfile::tempdir().unwrap();
    let mut alternate_store =
        ManagementStore::open(path.path().join("alternate.db"), alternate_anchor)
            .await
            .unwrap();
    alternate_store.ingest(&alternate_create).await.unwrap();
    alternate_store.ingest(&add_ordinary).await.unwrap();
    assert_eq!(alternate_store.apply_ready().await.unwrap(), 2);

    let recovering = SigningKey::generate();
    let credential = GenesisCredential::from_saved(*root.as_bytes(), original_anchor.genesis);
    let secret = AdmissionSecret::generate();
    let scope = AdmissionScope::new(*alternate_anchor.root.as_bytes(), 4);
    let (client_endpoint, server_endpoint, client, server) = pair(&ordinary, &recovering).await;
    let (recovered, served) = tokio::join!(
        recover_control_client(&client, &credential, server_endpoint.id()),
        serve_control_recovery(&server, &mut alternate_store, &scope, &secret),
    );
    assert!(recovered.is_err());
    assert!(served.is_err());
    assert_eq!(alternate_store.applied_count(), 2);
    assert!(
        !alternate_store
            .nodes()
            .iter()
            .any(|(node, _)| *node == recovering.verifying_key())
    );
    client_endpoint.close().await;
    server_endpoint.close().await;
}

#[tokio::test]
async fn revoked_old_grant_cannot_be_replayed_as_a_completed_recovery() {
    let (_path, root, _old_admin, ordinary, anchor, mut store) = prepared_member().await;
    let recovering = SigningKey::generate();
    let credential = GenesisCredential::from_saved(*root.as_bytes(), anchor.genesis);
    let secret = AdmissionSecret::generate();
    let scope = AdmissionScope::new(*anchor.root.as_bytes(), 3);

    let (client_endpoint, server_endpoint, client, server) = pair(&ordinary, &recovering).await;
    let (recovered, served) = tokio::join!(
        recover_control_client(&client, &credential, server_endpoint.id()),
        serve_control_recovery(&server, &mut store, &scope, &secret),
    );
    let recovered = recovered.unwrap();
    assert_eq!(served.unwrap(), recovered.grant_id);
    let old_grant = recovered.records.last().unwrap().clone();
    client_endpoint.close().await;
    server_endpoint.close().await;

    let auth = fixtures::replay(anchor, &recovered.records);
    let removal = fixtures::author(
        &auth,
        &root,
        ManagementAction::RemoveMember(recovering.verifying_key()),
        None,
        [9; 16],
        None,
    );
    store.ingest(&removal).await.unwrap();
    assert_eq!(store.apply_ready().await.unwrap(), 1);
    assert!(
        !store
            .nodes()
            .iter()
            .any(|(node, _)| *node == recovering.verifying_key())
    );

    let (client_endpoint, server_endpoint, client, server) = pair(&ordinary, &recovering).await;
    let signature = proof_signature(
        &root,
        &client,
        anchor,
        client_endpoint.id(),
        server_endpoint.id(),
    );
    let (received, served) = tokio::join!(
        async {
            let exchange = client.open_control_exchange().await.unwrap();
            exchange
                .send_message(ControlMessageFormat::Fixed { length: 64 }, &signature)
                .await
                .unwrap();
            let _history = exchange
                .recv_message(ControlMessageFormat::LengthPrefixed32 {
                    maximum: 16 * 1024 * 1024,
                })
                .await
                .unwrap();
            exchange
                .send_message(
                    ControlMessageFormat::LengthPrefixed32 {
                        maximum: 256 * 1024,
                    },
                    old_grant.header(),
                )
                .await
                .unwrap();
            exchange
                .recv_message(ControlMessageFormat::Fixed { length: 32 })
                .await
        },
        serve_control_recovery(&server, &mut store, &scope, &secret),
    );
    assert!(received.is_err(), "stale grant was acknowledged");
    assert!(served.is_err(), "stale grant completed recovery");
    assert!(
        !store
            .nodes()
            .iter()
            .any(|(node, _)| *node == recovering.verifying_key())
    );
    client_endpoint.close().await;
    server_endpoint.close().await;
}

// The TLS control channel alone releases no history or secret. The actual
// recovery protocol verifies the root/exporter proof before its first response.
#[derive(Debug)]
struct RecoveryControl;
impl EndpointAdmission for RecoveryControl {
    async fn admit(&self, control: &ControlConnection) -> std::io::Result<AdmissionOutcome> {
        if control.alpn() != RECOVERY_ALPN {
            return Err(std::io::Error::other("unexpected recovery ALPN"));
        }
        Ok(AdmissionOutcome::ControlOnlyWithConfirmation(
            ControlConfirmation::new(async { Ok(()) }),
        ))
    }
    fn is_current(&self, _control: &ControlConnection) -> bool {
        true
    }
}

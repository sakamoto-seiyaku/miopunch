//! Original root backup recovery through public durable nodes and real TLS/QUIC.
#[path = "../support/native_connections.rs"]
mod native_connections;
use crate::common::local_direct_resource_config;
use iroh::endpoint::RestrictedEndpoint;
use native_connections::{receive_field, send_field};

use std::net::Ipv4Addr;
use std::path::Path;
use std::time::Duration;

use iroh::{EndpointAddr, endpoint::Connection};
use miocube_native::admission_gate::ADMISSION_REQUEST_ALPN;
use miocube_native::daily_management::ManagementAction;
use miocube_native::genesis_recovery::GenesisCredential;
use miocube_native::management_auth::{ManagementRecord, fixtures};
use miocube_native::management_recovery::{
    MANAGEMENT_RECOVERY_ALPN, RecoveryRequest, RecoveryStage,
};
#[cfg(feature = "replica-test-hooks")]
use miocube_native::management_store::RecordCheckpoint;
use miocube_native::manual_admission::{AdmissionStage, ManualExchange, ManualInvitation};
use miocube_native::native_network::NativeNetwork;
use p2panda_auth::Access;
use p2panda_core::Hash;

fn original_backup(path: &Path) -> GenesisCredential {
    let saved = std::fs::read(path.join("genesis.credential")).unwrap();
    GenesisCredential::from_saved(
        saved[..32].try_into().unwrap(),
        Hash::from_bytes(saved[32..].try_into().unwrap()),
    )
}

async fn connect(
    client: &RestrictedEndpoint,
    server: &RestrictedEndpoint,
    alpn: &[u8],
) -> (Connection, Connection) {
    native_connections::member_pair(client, server, alpn).await
}

async fn ordinary_member(admin: &mut NativeNetwork, path: &Path) -> NativeNetwork {
    let mut node = NativeNetwork::join(path, admin.manual_invitation().unwrap())
        .await
        .unwrap();
    let ae = local_endpoint(admin).await;
    let ne = local_endpoint(&node).await;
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
            panic!("approved member must receive material")
        };
        node.complete_manual_admission(material).await.unwrap();
    };
    let (_, served) = tokio::join!(receiver, admin.serve_manual_admission(&server));
    served.unwrap();
    client.close(0u32.into(), b"admission done");
    server.close(0u32.into(), b"admission done");
    ne.close().await;
    ae.close().await;
    node
}

async fn local_endpoint(node: &NativeNetwork) -> RestrictedEndpoint {
    node.save_resource_configuration(&local_direct_resource_config())
        .unwrap();
    node.bind_endpoint(Ipv4Addr::LOCALHOST).await.unwrap()
}

async fn recovery_endpoint(node: &NativeNetwork) -> RestrictedEndpoint {
    let endpoint = local_endpoint(node).await;
    endpoint.set_alpns(vec![MANAGEMENT_RECOVERY_ALPN.to_vec()]);
    endpoint
}

#[tokio::test]
async fn two_appointments_keep_their_own_signed_prefix_after_encrypted_replacement() {
    use miocube_native::{
        device_operation::{DeviceAction, OperationJournal},
        native_client::NativeClient,
    };
    use p2panda_core::SigningKey;

    let (dir, _, original, member) = security_fixture().await;
    member.close().await;
    let path = dir.path().join("creator");
    let archive = dir.path().join("backup");
    let target = dir.path().join("replacement");
    let admin = creator_key(dir.path());
    let mut creator = NativeNetwork::open(&path).await.unwrap();
    let mut auth = fixtures::replay(
        original.anchor,
        &creator.management_history().await.unwrap(),
    );
    let mut candidates = Vec::new();
    for value in 0..3 {
        let candidate = SigningKey::generate().verifying_key();
        let record = fixtures::author(
            &auth,
            &admin,
            ManagementAction::AddMember(candidate),
            None,
            [value; 16],
            Some(&vec![value; 6 * 1024 * 1024]),
        );
        auth.accept_record(record.header(), record.body()).unwrap();
        creator
            .ingest_management_record(record.header(), record.body())
            .await
            .unwrap();
        candidates.push(candidate);
    }
    let mut expected = creator
        .management_history()
        .await
        .unwrap()
        .into_iter()
        .map(ManagementRecord::into_parts)
        .collect::<Vec<_>>();
    creator.close().await;
    let journal = |directory: &Path| {
        let bytes = std::fs::read(directory.join("device.operations")).unwrap();
        OperationJournal::from_storage_bytes(original.anchor, &bytes, 256 * 1024 * 1024).unwrap()
    };
    let creator = NativeClient::open(&path, Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    creator
        .export_recovery_card_to(dir.path().join("card"), Some("test-passphrase"))
        .await
        .unwrap();
    creator.acknowledge_recovery_saved().await.unwrap();
    let mut decisions = Vec::new();
    for candidate in candidates.into_iter().take(2) {
        let proposal = creator
            .propose_device_operation(DeviceAction::AppointAdministrator, candidate)
            .await
            .unwrap();
        let id = serde_json::from_value(proposal["operation"]["id"].clone()).unwrap();
        let result = creator.confirm_device_operation(id).await.unwrap();
        assert_eq!(result["effective_locally"], true);
        let saved = journal(&path);
        let entry = saved.get(id).unwrap();
        let approval = entry.approval.as_ref().unwrap();
        assert_eq!(approval.operation.description.target, candidate);
        assert_eq!(result["record"], serde_json::json!(approval.record_id()));
        expected.push((approval.record.clone(), None));
        assert!(entry.receipt_history() == expected);
        decisions.push((id, approval.clone(), expected.len()));
    }
    let witness = NativeClient::open(dir.path().join("member"), Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    witness.sync_services(creator.address()).await.unwrap();
    creator.close().await.unwrap();
    let creator = NativeClient::open(&path, Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let password = "shared history replacement";
    creator
        .prepare_node_replacement(&archive, password)
        .await
        .unwrap();
    let restored = NativeClient::restore_node_replacement_from(
        &archive,
        &target,
        Ipv4Addr::LOCALHOST,
        password,
    )
    .await
    .unwrap();
    assert!(!restored.status().await.replacement_ready);
    let qualified = restored
        .complete_node_replacement(witness.address())
        .await
        .unwrap();
    assert_eq!(qualified["ready"], true);
    restored.close().await.unwrap();
    let reopened = NativeClient::open(&target, Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    assert!(reopened.status().await.replacement_ready);
    let saved = journal(&target);
    for (id, approval, length) in decisions {
        let entry = saved.get(id).unwrap();
        assert_eq!(entry.approval.as_ref(), Some(&approval));
        assert!(
            entry.receipt_history() == expected[..length],
            "receipt {id}"
        );
    }
    reopened.close().await.unwrap();
    witness.close().await.unwrap();
}

#[tokio::test]
async fn interrupted_history_reopens_without_authority_and_finishes_recovery() {
    use p2panda_core::SigningKey;

    let (dir, root, original, mut member) = security_fixture().await;
    let admin = creator_key(dir.path());
    let mut auth = fixtures::replay(original.anchor, &member.management_history().await.unwrap());
    for value in 0..3 {
        let body = vec![value; 6 * 1024 * 1024];
        let record = fixtures::author(
            &auth,
            &admin,
            ManagementAction::AddMember(SigningKey::generate().verifying_key()),
            None,
            [value; 16],
            Some(&body),
        );
        auth.accept_record(record.header(), record.body()).unwrap();
        member
            .ingest_management_record(record.header(), record.body())
            .await
            .unwrap();
    }
    let expected = member.management_history().await.unwrap();
    let credential = GenesisCredential::from_saved(*root.as_bytes(), original.anchor.genesis);
    let path = dir.path().join("recovering");
    let provider = recovery_endpoint(&member).await;
    let mut node = NativeNetwork::recover(&path, &credential, provider.id())
        .await
        .unwrap();
    let endpoint = recovery_endpoint(&node).await;
    let (client, server) =
        native_connections::control_pair(&endpoint, &provider, MANAGEMENT_RECOVERY_ALPN).await;
    let observer = sqlx::SqlitePool::connect_with(
        sqlx::sqlite::SqliteConnectOptions::new()
            .filename(path.join("management.sqlite"))
            .read_only(true),
    )
    .await
    .unwrap();
    let disconnect = async {
        loop {
            let cursor: Option<i64> = sqlx::query_scalar(
                "SELECT cursor FROM admission_history_stage WHERE complete=0 AND cursor>0",
            )
            .fetch_optional(&observer)
            .await
            .unwrap();
            if let Some(cursor) = cursor {
                client.close(0u32.into(), b"end contact after verified page");
                return cursor;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let (result, _, cursor) = tokio::join!(
        node.restore_management(&client),
        member.serve_management_recovery(&server),
        tokio::time::timeout(Duration::from_secs(15), disconnect)
    );
    assert!(result.is_err());
    assert!(cursor.unwrap() < expected.len() as i64);
    observer.close().await;
    endpoint.close().await;
    node.close().await;
    let mut node = NativeNetwork::open(&path).await.unwrap();
    assert_eq!(node.status().applied_count, 0);
    assert_eq!(
        node.recovery_progress().await.unwrap().stage,
        RecoveryStage::AwaitingProof
    );
    let endpoint = recovery_endpoint(&node).await;
    let (client, server) =
        native_connections::control_pair(&endpoint, &provider, MANAGEMENT_RECOVERY_ALPN).await;
    let (restored, served) = tokio::join!(
        node.restore_management(&client),
        member.serve_management_recovery(&server)
    );
    let restored = restored.unwrap();
    assert_eq!(served.unwrap().authorization, restored.authorization);
    assert_eq!(restored.stage, RecoveryStage::Complete);
    assert_eq!(
        node.management_history().await.unwrap()[..expected.len()],
        expected
    );
    endpoint.close().await;
    provider.close().await;
    node.close().await;
    member.close().await;
}

#[tokio::test]
async fn formal_entry_restores_original_network_when_all_old_administrators_are_offline() {
    let dir = tempfile::tempdir().unwrap();
    let cp = dir.path().join("original-device");
    let mp = dir.path().join("ordinary-member");
    let rp = dir.path().join("new-device");
    let mut creator = NativeNetwork::create(&cp).await.unwrap();
    let mut member = ordinary_member(&mut creator, &mp).await;
    let original = creator.status();
    let backup = original_backup(&cp);
    creator.close().await; // Every old administrator endpoint/store is offline.
    let me = recovery_endpoint(&member).await;
    let mut recovered = NativeNetwork::recover(&rp, &backup, me.id()).await.unwrap();
    let new_id = recovered.status().node_id;
    assert_ne!(new_id, original.node_id);
    assert_ne!(new_id, original.anchor.root);
    assert_eq!(recovered.status().anchor, original.anchor);
    assert_eq!(recovered.status().applied_count, 0);
    assert_eq!(
        recovered.admission_stage(),
        AdmissionStage::AwaitingApproval
    );
    assert_eq!(
        recovered.recovery_progress().await.unwrap().stage,
        RecoveryStage::AwaitingProof
    );
    let re = recovery_endpoint(&recovered).await;
    let (client, server) =
        native_connections::control_pair(&re, &me, MANAGEMENT_RECOVERY_ALPN).await;
    let (restored, served) = tokio::join!(
        recovered.restore_management(&client),
        member.serve_management_recovery(&server)
    );
    let restored = restored.unwrap();
    assert_eq!(served.unwrap().authorization, restored.authorization);
    assert_eq!(restored.stage, RecoveryStage::Complete);
    assert_eq!(recovered.admission_stage(), AdmissionStage::Complete);
    assert!(
        recovered
            .status()
            .members
            .contains(&(new_id, Access::manage()))
    );
    assert!(
        recovered
            .status()
            .members
            .contains(&(original.node_id, Access::manage()))
    );
    assert!(
        !recovered
            .status()
            .members
            .iter()
            .any(|(id, _)| *id == original.anchor.root)
    );
    assert!(
        member
            .status()
            .members
            .contains(&(member.status().node_id, Access::read()))
    );
    assert!(member.manual_requests().await.unwrap().is_empty());
    let mut session = recovered.begin_management_session();
    let added = recovered
        .manage(
            &mut session,
            ManagementAction::AddMember(p2panda_core::SigningKey::generate().verifying_key()),
        )
        .await
        .unwrap();
    assert_eq!(added.effective_access, Some(Access::read()));
    re.close().await;
    me.close().await;
    recovered.close().await;
    let recovered = NativeNetwork::open(&rp).await.unwrap();
    assert_eq!(recovered.status().node_id, new_id);
    assert_eq!(recovered.status().anchor, original.anchor);
    assert_eq!(
        recovered.recovery_progress().await.unwrap().stage,
        RecoveryStage::Complete
    );
    assert_eq!(recovered.admission_stage(), AdmissionStage::Complete);
    assert!(
        recovered
            .status()
            .members
            .contains(&(original.node_id, Access::manage()))
    );
    recovered.close().await;
    member.close().await;
}

#[tokio::test]
async fn ordinary_contact_requires_root_proof_but_no_secret_history_or_old_approval() {
    let dir = tempfile::tempdir().unwrap();
    let cp = dir.path().join("offline-original");
    let mp = dir.path().join("only-online-member");
    let mut creator = NativeNetwork::create(&cp).await.unwrap();
    let mut member = ordinary_member(&mut creator, &mp).await;
    let backup = original_backup(&cp);
    let anchor = creator.status().anchor;
    creator.close().await;
    let me = recovery_endpoint(&member).await;
    // An authenticated device knows the public network/contact but lacks the
    // root backup, current shared secret, history and ordinary approval.
    let attacker = NativeNetwork::join(
        dir.path().join("unproved"),
        ManualInvitation {
            anchor,
            contact: me.id(),
        },
    )
    .await
    .unwrap();
    let ae = recovery_endpoint(&attacker).await;
    let (client, server) =
        native_connections::control_pair(&ae, &me, MANAGEMENT_RECOVERY_ALPN).await;
    let request = RecoveryRequest {
        target: attacker.status().node_id,
        attempt: [7; 16],
    };
    let before = member.status();
    let (disclosed, served) = tokio::join!(
        async {
            let exchange = client.open_control_exchange().await.unwrap();
            let (send, recv) = (&exchange, &exchange);
            send_field(send, &[0; 64]).await.unwrap();
            let _ = send_field(send, &request.attempt).await;
            let mut first = [0; 1];
            receive_field(recv, &mut first).await
        },
        member.serve_management_recovery(&server)
    );
    assert!(
        disclosed.is_err(),
        "history/secret disclosed before root verification"
    );
    assert!(served.is_err());
    assert_eq!(member.status(), before);
    assert_eq!(
        member
            .served_management_recovery(request)
            .await
            .unwrap()
            .stage,
        RecoveryStage::AwaitingProof
    );
    ae.close().await;
    attacker.close().await;

    let mut recovered = NativeNetwork::recover(dir.path().join("recovering"), &backup, me.id())
        .await
        .unwrap();
    assert_eq!(recovered.status().applied_count, 0);
    assert_eq!(
        recovered.admission_stage(),
        AdmissionStage::AwaitingApproval
    );
    let re = recovery_endpoint(&recovered).await;
    let (client, server) =
        native_connections::control_pair(&re, &me, MANAGEMENT_RECOVERY_ALPN).await;
    let (restored, served) = tokio::join!(
        recovered.restore_management(&client),
        member.serve_management_recovery(&server)
    );
    assert_eq!(restored.unwrap().stage, RecoveryStage::Complete);
    assert_eq!(served.unwrap().stage, RecoveryStage::Complete);
    assert_eq!(recovered.admission_stage(), AdmissionStage::Complete);
    assert!(member.manual_requests().await.unwrap().is_empty());
    assert_eq!(member.status().applied_count, 3);
    re.close().await;
    me.close().await;
    recovered.close().await;
    member.close().await;
}

#[cfg(feature = "replica-test-hooks")]
fn recovery_checkpoint_command() -> tokio::process::Command {
    // Libtest omits the integration crate name from its test names.
    let (_, worker) = concat!(module_path!(), "::recovery_checkpoint_worker")
        .split_once("::")
        .unwrap();
    let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", worker, "--nocapture"])
        .kill_on_drop(true);
    command
}

#[cfg(feature = "replica-test-hooks")]
#[test]
fn recovery_checkpoint_worker() {
    let Ok(node_path) = std::env::var("MIO36_NODE_PATH") else {
        return;
    };
    let wanted = match std::env::var("MIO36_CHECKPOINT").unwrap().as_str() {
        "AuthorizationSaved" => RecordCheckpoint::AuthorizationSaved,
        "RecoveryRejoinPrepared" => RecordCheckpoint::RecoveryRejoinPrepared,
        "RecoveryRejoinPublished" => RecordCheckpoint::RecoveryRejoinPublished,
        _ => panic!("unknown recovery checkpoint"),
    };
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let mut node = NativeNetwork::open(node_path).await.unwrap();
        node.set_replica_checkpoint_observer(|stage| {
            if format!("{stage:?}") == std::env::var("MIO36_CHECKPOINT").unwrap() {
                eprintln!("MIO36_CRASH actual_process_exit_at={stage:?}");
                std::process::exit(86);
            }
        });
        if wanted == RecordCheckpoint::AuthorizationSaved {
            let endpoint = recovery_endpoint(&node).await;
            let contact = std::env::var("MIO36_CONTACT").unwrap().parse().unwrap();
            let address = std::env::var("MIO36_ADDRESS").unwrap().parse().unwrap();
            let connection = endpoint
                .connect_control(
                    EndpointAddr::new(contact).with_ip_addr(address),
                    MANAGEMENT_RECOVERY_ALPN,
                )
                .await
                .unwrap();
            let connection = std::sync::Arc::new(connection);
            node.restore_management(&connection).await.unwrap();
        } else {
            let bytes: [u8; 96] =
                std::fs::read(std::env::var("MIO36_REJOIN_INVITATION_PATH").unwrap())
                    .unwrap()
                    .try_into()
                    .unwrap();
            node.begin_rejoin(ManualInvitation::decode(&bytes).unwrap())
                .await
                .unwrap();
        }
        panic!("actual recovery checkpoint was not reached: {wanted:?}");
    });
}

#[cfg(feature = "replica-test-hooks")]
#[tokio::test]
async fn process_exit_after_authorization_save_resumes_same_root_grant_without_approval() {
    let dir = tempfile::tempdir().unwrap();
    let cp = dir.path().join("offline-original");
    let mp = dir.path().join("ordinary-member");
    let rp = dir.path().join("recovering");
    let mut creator = NativeNetwork::create(&cp).await.unwrap();
    let mut member = ordinary_member(&mut creator, &mp).await;
    let original = creator.status();
    let backup = original_backup(&cp);
    creator.close().await;
    let me = recovery_endpoint(&member).await;
    let recovered = NativeNetwork::recover(&rp, &backup, me.id()).await.unwrap();
    let identity = recovered.status().node_id;
    let request = recovered.recovery_progress().await.unwrap().request;
    recovered.close().await;

    let child = recovery_checkpoint_command()
        .env("MIO36_CHECKPOINT", "AuthorizationSaved")
        .env("MIO36_NODE_PATH", &rp)
        .env("MIO36_CONTACT", me.id().to_string())
        .env(
            "MIO36_ADDRESS",
            me.addr().ip_addrs().next().unwrap().to_string(),
        )
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let serving = async {
        let connection = me
            .accept()
            .await
            .unwrap()
            .accept_control()
            .unwrap()
            .await
            .unwrap();
        let _ = member.serve_management_recovery(&connection).await;
    };
    let exit = tokio::time::timeout(Duration::from_secs(20), child.wait_with_output());
    tokio::pin!(exit);
    let output = tokio::select! {
        output = &mut exit => output,
        () = serving => exit.await,
    }
    .expect("recovery worker exits at the saved grant")
    .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(86), "{stderr}");
    assert!(
        stderr.contains("MIO36_CRASH actual_process_exit_at=AuthorizationSaved"),
        "{stderr}"
    );
    me.close().await;

    let recovered = NativeNetwork::open(&rp).await.unwrap();
    let before = recovered.recovery_progress().await.unwrap();
    assert_eq!(before.request, request);
    assert_eq!(recovered.status().node_id, identity);
    assert_eq!(recovered.status().anchor, original.anchor);
    assert_eq!(
        recovered.admission_stage(),
        AdmissionStage::PendingMaterials
    );
    let first_grant = before
        .authorization
        .expect("signed grant survives process exit");

    // The recipient saved its grant before the provider saw it. Advance the
    // provider's history so recovery has to reuse the original grant.
    let mut creator = NativeNetwork::open(&cp).await.unwrap();
    let mut session = creator.begin_management_session();
    creator
        .manage(
            &mut session,
            ManagementAction::AddMember(p2panda_core::SigningKey::generate().verifying_key()),
        )
        .await
        .unwrap();
    let record = creator.management_history().await.unwrap().pop().unwrap();
    member
        .ingest_management_record(record.header(), record.body())
        .await
        .unwrap();
    creator.close().await;

    // Stop and replay both durable stores, not only the crashed endpoint.
    recovered.close().await;
    member.close().await;
    let mut recovered = NativeNetwork::open(&rp).await.unwrap();
    let mut member = NativeNetwork::open(&mp).await.unwrap();
    let re = recovery_endpoint(&recovered).await;
    let me = recovery_endpoint(&member).await;
    let (c, s) = native_connections::control_pair(&re, &me, MANAGEMENT_RECOVERY_ALPN).await;
    let (restored, served) = tokio::join!(
        recovered.restore_management(&c),
        member.serve_management_recovery(&s)
    );
    let restored = restored.unwrap();
    let served = served.unwrap();
    assert_eq!(restored.request, request);
    assert_eq!(restored.authorization, Some(first_grant));
    assert_eq!(restored.authorization, served.authorization);
    assert_eq!(restored.stage, RecoveryStage::Complete);
    assert_eq!(served.stage, RecoveryStage::Complete);
    assert_eq!(recovered.admission_stage(), AdmissionStage::Complete);
    assert_eq!(recovered.status().applied_count, 4);
    assert_eq!(member.status().applied_count, 4);
    assert!(
        recovered
            .status()
            .members
            .contains(&(original.node_id, Access::manage()))
    );
    assert!(
        member
            .status()
            .members
            .contains(&(member.status().node_id, Access::read()))
    );
    assert!(member.manual_requests().await.unwrap().is_empty());
    re.close().await;
    me.close().await;
    recovered.close().await;
    let recovered = NativeNetwork::open(&rp).await.unwrap();
    assert_eq!(recovered.recovery_progress().await.unwrap(), restored);
    assert_eq!(recovered.admission_stage(), AdmissionStage::Complete);
    recovered.close().await;
    member.close().await;
}

// Additional adversarial checks use genuine root signatures and TLS streams.
fn creator_key(directory: &Path) -> p2panda_core::SigningKey {
    let saved = std::fs::read(directory.join("creator/node.key")).unwrap();
    p2panda_core::SigningKey::from_bytes(&saved.try_into().unwrap())
}

async fn security_fixture() -> (
    tempfile::TempDir,
    p2panda_core::SigningKey,
    miocube_native::native_network::NodeStatus,
    NativeNetwork,
) {
    let dir = tempfile::tempdir().unwrap();
    let cp = dir.path().join("creator");
    let mut creator = NativeNetwork::create(&cp).await.unwrap();
    let member = ordinary_member(&mut creator, &dir.path().join("member")).await;
    let saved = std::fs::read(cp.join("genesis.credential")).unwrap();
    let root = p2panda_core::SigningKey::from_bytes(&saved[..32].try_into().unwrap());
    let original = creator.status();
    creator.close().await;
    (dir, root, original, member)
}

#[tokio::test]
async fn client_serves_another_recovery_while_a_recipient_processes_history() {
    use miocube_native::{native_client::NativeClient, recovery_card::RecoveryCard};

    let (dir, root, original, member) = security_fixture().await;
    let local = local_direct_resource_config();
    member.save_resource_configuration(&local).unwrap();
    member.close().await;
    let provider = NativeClient::open(dir.path().join("member"), Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let address = provider.address();
    let backup = GenesisCredential::from_saved(*root.as_bytes(), original.anchor.genesis);
    let first_path = dir.path().join("first");
    let mut first = NativeNetwork::recover(&first_path, &backup, address.id)
        .await
        .unwrap();
    let second_path = dir.path().join("second");
    let second = NativeClient::prepare_management_recovery(
        &second_path,
        &RecoveryCard::new(*root.as_bytes(), original.anchor.genesis),
        address.id,
        Ipv4Addr::LOCALHOST,
        local,
    )
    .await
    .unwrap();
    let first_endpoint = recovery_endpoint(&first).await;
    let udp = *address
        .ip_addrs()
        .next()
        .expect("provider must advertise local UDP");
    let first_contact = first_endpoint
        .connect_control(
            EndpointAddr::new(address.id).with_ip_addr(udp),
            MANAGEMENT_RECOVERY_ALPN,
        )
        .await
        .unwrap();
    let proof = signed_proof(
        &root,
        &first_contact,
        original.anchor,
        first_endpoint.id(),
        address.id,
    );
    let exchange = first_contact.open_control_exchange().await.unwrap();
    send_field(&exchange, &proof).await.unwrap();
    let request = first.recovery_progress().await.unwrap().request;
    send_field(&exchange, &request.attempt).await.unwrap();
    let mut len = [0; 4];
    receive_field(&exchange, &mut len).await.unwrap();
    let mut history = vec![0; u32::from_be_bytes(len) as usize];
    receive_field(&exchange, &mut history).await.unwrap();
    let (_, originals): (Option<Hash>, Vec<(Vec<u8>, Option<Vec<u8>>)>) =
        p2panda_core::cbor::decode_cbor_strict(history.as_slice()).unwrap();
    let mut auth = miocube_native::management_auth::ManagementAuth::new(original.anchor);
    for (header, body) in originals {
        auth.accept_record(&header, body.as_deref()).unwrap();
    }

    // The first recipient holds its exchange open after receiving real history.
    // A second valid request must be accepted and committed in that interval.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    tokio::time::timeout_at(deadline, provider.state_snapshot())
        .await
        .expect("provider remains readable during recovery")
        .unwrap();
    let result = tokio::time::timeout_at(
        deadline,
        second.restore_management_authority(address.clone()),
    )
    .await
    .expect("second recovery completes while the first exchange is open")
    .unwrap();
    assert_eq!(result["stage"], "Complete");
    assert!(first_contact.close_reason().is_none());
    let grant =
        ManagementRecord::recovery_grant(&auth, &root, request.target, auth.recovery_offer())
            .unwrap();
    send_field(&exchange, &(grant.header().len() as u32).to_be_bytes())
        .await
        .unwrap();
    send_field(&exchange, grant.header()).await.unwrap();
    let mut acknowledged = [0; 32];
    receive_field(&exchange, &mut acknowledged).await.unwrap();
    let grant_id = Hash::digest(grant.header());
    assert_eq!(&acknowledged, grant_id.as_bytes());
    first_contact.close(0u32.into(), b"retry saved grant");
    let retry = first_endpoint
        .connect_control(
            EndpointAddr::new(address.id).with_ip_addr(udp),
            MANAGEMENT_RECOVERY_ALPN,
        )
        .await
        .unwrap();
    let restored = first.restore_management(&retry).await.unwrap();
    assert_eq!(restored.authorization, Some(grant_id));
    assert_eq!(restored.stage, RecoveryStage::Complete);
    first_endpoint.close().await;
    first.close().await;
    second.close().await.unwrap();
    let first = NativeNetwork::open(first_path).await.unwrap();
    assert_eq!(first.recovery_progress().await.unwrap(), restored);
    first.close().await;
    let reopened = NativeNetwork::open(second_path).await.unwrap();
    assert_eq!(
        reopened.recovery_progress().await.unwrap().stage,
        RecoveryStage::Complete
    );
    reopened.close().await;
    provider.close().await.unwrap();
    let mut provider = NativeNetwork::open(dir.path().join("member"))
        .await
        .unwrap();
    assert_eq!(
        provider.served_management_recovery(request).await.unwrap(),
        restored
    );
    provider.close().await;
}

fn signed_proof(
    root: &p2panda_core::SigningKey,
    c: &(impl miocube_native::control_protocol::AuthenticatedControl + ?Sized),
    anchor: miocube_native::management_auth::NetworkAnchor,
    recovering: iroh_base::EndpointId,
    contact: iroh_base::EndpointId,
) -> [u8; 64] {
    root.sign(&root_statement(c, anchor, recovering, contact))
        .to_bytes()
}

fn root_statement(
    c: &(impl miocube_native::control_protocol::AuthenticatedControl + ?Sized),
    anchor: miocube_native::management_auth::NetworkAnchor,
    recovering: iroh_base::EndpointId,
    contact: iroh_base::EndpointId,
) -> Vec<u8> {
    let mut binding = [0; 32];
    c.export_keying_material(&mut binding, b"EXPORTER-Channel-Binding", b"")
        .unwrap();
    let mut statement = b"miocube/genesis-recovery/v1\0".to_vec();
    statement.extend_from_slice(anchor.root.as_bytes());
    statement.extend_from_slice(anchor.genesis.as_bytes());
    statement.extend_from_slice(recovering.as_bytes());
    statement.extend_from_slice(contact.as_bytes());
    statement.extend_from_slice(&binding);
    statement
}

fn root_record(
    root: &p2panda_core::SigningKey,
    action: p2panda_auth::group::GroupAction<p2panda_core::VerifyingKey>,
    dependencies: Vec<Hash>,
    log_id: [u8; 16],
) -> miocube_native::management_store::ManagementRecord {
    use miocube_native::management_auth::ManagementExtension;
    miocube_native::management_store::ManagementRecord::new(
        p2panda_core::Header::<ManagementExtension>::builder()
            .build(
                root,
                ManagementExtension {
                    version: 1,
                    log_id,
                    group: p2panda_auth::GroupsExtensionArgs {
                        group_id: root.verifying_key(),
                        action,
                        dependencies,
                    },
                },
            )
            .encode(),
        None,
    )
}

async fn invalid_saved_credential(wrong_root: bool) {
    let (dir, root, original, mut member) = security_fixture().await;
    let me = recovery_endpoint(&member).await;
    let credential = if wrong_root {
        GenesisCredential::new(
            p2panda_core::SigningKey::generate(),
            original.anchor.genesis,
        )
    } else {
        let (alternate, _) = ManagementRecord::create(&root, original.node_id).unwrap();
        GenesisCredential::from_saved(*root.as_bytes(), alternate.genesis)
    };
    let mut node = NativeNetwork::recover(dir.path().join("recovering"), &credential, me.id())
        .await
        .unwrap();
    let re = recovery_endpoint(&node).await;
    let (c, s) = native_connections::control_pair(&re, &me, MANAGEMENT_RECOVERY_ALPN).await;
    let before = member.status();
    let (received, served) = tokio::join!(
        node.restore_management(&c),
        member.serve_management_recovery(&s)
    );
    assert!(received.is_err() && served.is_err());
    assert_eq!(node.status().applied_count, 0);
    assert_eq!(node.admission_stage(), AdmissionStage::AwaitingApproval);
    assert_eq!(
        node.recovery_progress().await.unwrap().stage,
        RecoveryStage::AwaitingProof
    );
    assert_eq!(member.status(), before);
    re.close().await;
    me.close().await;
    node.close().await;
    member.close().await;
}

#[derive(Clone, Copy)]
enum InvalidGrant {
    Target,
    OldLog,
    OldDependencies,
}

async fn rejected_signed_grant(fault: InvalidGrant) {
    use miocube_native::management_auth::ManagementExtension;
    use p2panda_auth::group::{GroupAction, GroupMember};
    let (dir, root, original, mut member) = security_fixture().await;
    let me = recovery_endpoint(&member).await;
    let node = NativeNetwork::join(
        dir.path().join("raw-device"),
        ManualInvitation {
            anchor: original.anchor,
            contact: me.id(),
        },
    )
    .await
    .unwrap();
    let re = recovery_endpoint(&node).await;
    let (c, s) = native_connections::control_pair(&re, &me, MANAGEMENT_RECOVERY_ALPN).await;
    let records = member.management_history().await.unwrap();
    let old_log = p2panda_core::Header::<ManagementExtension>::decode(records[0].header())
        .unwrap()
        .extensions
        .log_id;
    let heads = vec![Hash::digest(records.last().unwrap().header())];
    let target = if matches!(fault, InvalidGrant::Target) {
        p2panda_core::SigningKey::generate().verifying_key()
    } else {
        node.status().node_id
    };
    let grant = root_record(
        &root,
        GroupAction::Add {
            member: GroupMember::Individual(target),
            access: Access::manage(),
        },
        if matches!(fault, InvalidGrant::OldDependencies) {
            vec![original.anchor.genesis]
        } else {
            heads
        },
        if matches!(fault, InvalidGrant::OldLog) {
            old_log
        } else {
            rand::random()
        },
    );
    let signature = signed_proof(&root, &c, original.anchor, re.id(), me.id());
    let request = RecoveryRequest {
        target: node.status().node_id,
        attempt: [11; 16],
    };
    let before = member.status();
    let (read, served) = tokio::join!(
        async {
            let exchange = c.open_control_exchange().await.unwrap();
            let (send, recv) = (&exchange, &exchange);
            send_field(send, &signature).await.unwrap();
            send_field(send, &request.attempt).await.unwrap();
            let mut len = [0; 4];
            receive_field(recv, &mut len).await.unwrap();
            let mut history = vec![0; u32::from_be_bytes(len) as usize];
            receive_field(recv, &mut history).await.unwrap();
            send_field(send, &(grant.header().len() as u32).to_be_bytes())
                .await
                .unwrap();
            send_field(send, grant.header()).await.unwrap();
            let mut ack = [0; 32];
            receive_field(recv, &mut ack).await
        },
        member.serve_management_recovery(&s)
    );
    assert!(read.is_err() && served.is_err());
    assert_eq!(member.status(), before);
    let progress = member.served_management_recovery(request).await.unwrap();
    assert_eq!(progress.stage, RecoveryStage::ProofVerified);
    assert!(progress.authorization.is_none());
    re.close().await;
    me.close().await;
    node.close().await;
    member.close().await;
}

async fn send_history_fixture(
    connection: &(impl miocube_native::control_protocol::AuthenticatedControl + ?Sized),
    root: &p2panda_core::SigningKey,
    anchor: miocube_native::management_auth::NetworkAnchor,
    local: iroh_base::EndpointId,
    authorization: Option<Hash>,
    records: &[miocube_native::management_store::ManagementRecord],
) {
    let exchange = connection.accept_control_exchange().await.unwrap();
    let (send, recv) = (&exchange, &exchange);
    let mut signature = [0; 64];
    let mut attempt = [0; 16];
    receive_field(recv, &mut signature).await.unwrap();
    receive_field(recv, &mut attempt).await.unwrap();
    assert!(root.verifying_key().verify(
        &root_statement(connection, anchor, connection.remote_id(), local),
        &p2panda_core::Signature::from_bytes(&signature),
    ));
    let raw: Vec<_> = records
        .iter()
        .map(|record| (record.header().to_vec(), record.body().map(<[u8]>::to_vec)))
        .collect();
    let wire = p2panda_core::cbor::encode_cbor(&(authorization, raw)).unwrap();
    send_field(send, &(wire.len() as u32).to_be_bytes())
        .await
        .unwrap();
    send_field(send, &wire).await.unwrap();
    // The legitimate receiver rejects this genuine signed but unacceptable
    // snapshot before authoring/acknowledging a grant or accepting a secret.
    let mut ack = [0; 1];
    assert!(receive_field(recv, &mut ack).await.is_err());
}

async fn replicate(source: &NativeNetwork, receiver: &mut NativeNetwork) {
    use miocube_native::admission_gate::ProtocolScope;
    use miocube_native::offline_replica::REPLICA_ALPN;
    source
        .admission_gate()
        .register_protocol(REPLICA_ALPN, ProtocolScope::Member);
    receiver
        .admission_gate()
        .register_protocol(REPLICA_ALPN, ProtocolScope::Member);
    let se = local_endpoint(&source).await;
    let re = local_endpoint(&receiver).await;
    se.set_alpns(vec![REPLICA_ALPN.to_vec()]);
    re.set_alpns(vec![REPLICA_ALPN.to_vec()]);
    let (c, s) = connect(&re, &se, REPLICA_ALPN).await;
    let (received, served) = tokio::join!(receiver.sync_replica(&c), source.serve_replica(&s));
    assert!(received.unwrap().complete());
    served.unwrap();
    re.close().await;
    se.close().await;
}

#[tokio::test]
async fn wrong_saved_root_cannot_read_history_or_gain_authority() {
    invalid_saved_credential(true).await;
}

#[tokio::test]
async fn same_root_other_signed_create_hash_cannot_replace_original_backup_pin() {
    invalid_saved_credential(false).await;
}

#[tokio::test]
async fn root_proof_for_substituted_target_cannot_read_history_or_secret() {
    let (dir, root, original, mut member) = security_fixture().await;
    let me = recovery_endpoint(&member).await;
    let node = NativeNetwork::join(
        dir.path().join("raw-device"),
        ManualInvitation {
            anchor: original.anchor,
            contact: me.id(),
        },
    )
    .await
    .unwrap();
    let re = recovery_endpoint(&node).await;
    let (c, s) = native_connections::control_pair(&re, &me, MANAGEMENT_RECOVERY_ALPN).await;
    let other = iroh::SecretKey::generate().public();
    let signature = signed_proof(&root, &c, original.anchor, other, me.id());
    let before = member.status();
    let (read, served) = tokio::join!(
        async {
            let exchange = c.open_control_exchange().await.unwrap();
            let (send, recv) = (&exchange, &exchange);
            send_field(send, &signature).await.unwrap();
            let _ = send_field(send, &[9; 16]).await;
            let mut first = [0; 1];
            receive_field(recv, &mut first).await
        },
        member.serve_management_recovery(&s)
    );
    assert!(read.is_err() && served.is_err());
    assert_eq!(member.status(), before);
    re.close().await;
    me.close().await;
    node.close().await;
    member.close().await;
}

#[tokio::test]
async fn signed_grant_for_replaced_target_is_rejected() {
    rejected_signed_grant(InvalidGrant::Target).await;
}

#[tokio::test]
async fn signed_grant_reusing_old_root_log_cannot_complete_recovery() {
    rejected_signed_grant(InvalidGrant::OldLog).await;
}

#[tokio::test]
async fn signed_grant_using_old_history_tips_cannot_complete_recovery() {
    rejected_signed_grant(InvalidGrant::OldDependencies).await;
}

#[tokio::test]
async fn persisted_root_proof_is_not_accepted_on_a_replayed_tls_session() {
    let (dir, root, original, mut member) = security_fixture().await;
    let me = recovery_endpoint(&member).await;
    let node = NativeNetwork::join(
        dir.path().join("raw-device"),
        ManualInvitation {
            anchor: original.anchor,
            contact: me.id(),
        },
    )
    .await
    .unwrap();
    let re = recovery_endpoint(&node).await;
    let request = RecoveryRequest {
        target: node.status().node_id,
        attempt: [13; 16],
    };
    let (c, s) = native_connections::control_pair(&re, &me, MANAGEMENT_RECOVERY_ALPN).await;
    let old_signature = signed_proof(&root, &c, original.anchor, re.id(), me.id());
    let (_, served) = tokio::join!(
        async {
            let exchange = c.open_control_exchange().await.unwrap();
            let (send, recv) = (&exchange, &exchange);
            send_field(send, &old_signature).await.unwrap();
            send_field(send, &request.attempt).await.unwrap();
            let mut len = [0; 4];
            receive_field(recv, &mut len).await.unwrap();
            let mut history = vec![0; u32::from_be_bytes(len) as usize];
            receive_field(recv, &mut history).await.unwrap();
            c.close(0u32.into(), b"interrupt after genuine proof");
        },
        member.serve_management_recovery(&s)
    );
    assert!(served.is_err());
    assert_eq!(
        member
            .served_management_recovery(request)
            .await
            .unwrap()
            .stage,
        RecoveryStage::ProofVerified
    );
    re.close().await;
    me.close().await;
    member.close().await;
    let mut member = NativeNetwork::open(dir.path().join("member"))
        .await
        .unwrap();
    let me = recovery_endpoint(&member).await;
    let re = recovery_endpoint(&node).await;
    let (c, s) = native_connections::control_pair(&re, &me, MANAGEMENT_RECOVERY_ALPN).await;
    let before = member.status();
    let (read, served) = tokio::join!(
        async {
            let exchange = c.open_control_exchange().await.unwrap();
            let (send, recv) = (&exchange, &exchange);
            send_field(send, &old_signature).await.unwrap();
            let _ = send_field(send, &request.attempt).await;
            let mut first = [0; 1];
            receive_field(recv, &mut first).await
        },
        member.serve_management_recovery(&s)
    );
    assert!(read.is_err() && served.is_err());
    assert_eq!(member.status(), before);
    assert_eq!(
        member
            .served_management_recovery(request)
            .await
            .unwrap()
            .stage,
        RecoveryStage::ProofVerified
    );
    re.close().await;
    me.close().await;
    node.close().await;
    member.close().await;
}

#[tokio::test]
async fn same_root_alternate_signed_history_cannot_replace_canonical_network_after_proof() {
    let (dir, root, original, member) = security_fixture().await;
    let me = recovery_endpoint(&member).await;
    let (alternate_anchor, create) = ManagementRecord::create(&root, original.node_id).unwrap();
    assert_ne!(alternate_anchor.genesis, original.anchor.genesis);
    let admin = creator_key(dir.path());
    let auth = fixtures::replay(alternate_anchor, std::slice::from_ref(&create));
    let member_grant = ManagementRecord::author(
        &auth,
        &admin,
        ManagementAction::AddMember(member.status().node_id),
        None,
    )
    .unwrap();
    let fork = vec![create, member_grant];
    let alternate = fixtures::replay(alternate_anchor, &fork);
    assert!(
        alternate
            .nodes()
            .contains(&(member.status().node_id, Access::read()))
    );
    let credential = GenesisCredential::from_saved(*root.as_bytes(), original.anchor.genesis);
    let mut node = NativeNetwork::recover(dir.path().join("recovering"), &credential, me.id())
        .await
        .unwrap();
    let re = recovery_endpoint(&node).await;
    let (c, s) = native_connections::control_pair(&re, &me, MANAGEMENT_RECOVERY_ALPN).await;
    let (restored, _) = tokio::join!(
        node.restore_management(&c),
        send_history_fixture(&s, &root, original.anchor, me.id(), None, &fork)
    );
    assert!(restored.is_err());
    assert_eq!(node.status().anchor, original.anchor);
    assert_eq!(node.status().applied_count, 0);
    assert_eq!(node.admission_stage(), AdmissionStage::AwaitingApproval);
    assert_eq!(
        node.recovery_progress().await.unwrap().stage,
        RecoveryStage::AwaitingProof
    );
    re.close().await;
    me.close().await;
    node.close().await;
    member.close().await;
}

#[tokio::test]
async fn old_signed_recovery_snapshot_cannot_reverse_current_verified_demotion() {
    let (dir, root, original, mut member) = security_fixture().await;
    let me = recovery_endpoint(&member).await;
    let credential = GenesisCredential::from_saved(*root.as_bytes(), original.anchor.genesis);
    let mut node = NativeNetwork::recover(dir.path().join("recovering"), &credential, me.id())
        .await
        .unwrap();
    let re = recovery_endpoint(&node).await;
    let (c, s) = native_connections::control_pair(&re, &me, MANAGEMENT_RECOVERY_ALPN).await;
    let (restored, served) = tokio::join!(
        node.restore_management(&c),
        member.serve_management_recovery(&s)
    );
    let old = restored.unwrap();
    served.unwrap();
    let old_history = node.management_history().await.unwrap();
    re.close().await;
    me.close().await;
    let target = node.status().node_id;
    let mut session = node.begin_management_session();
    node.confirm_genesis_action(
        &mut session,
        GenesisCredential::from_saved(*root.as_bytes(), original.anchor.genesis),
        ManagementAction::DemoteAdministrator(target),
        Duration::from_secs(60),
    )
    .unwrap();
    node.manage(&mut session, ManagementAction::DemoteAdministrator(target))
        .await
        .unwrap();
    replicate(&node, &mut member).await;
    let before = node.status();
    assert!(before.members.contains(&(target, Access::read())));
    assert!(node.recovery_progress().await.is_err());
    assert!(
        member
            .served_management_recovery(old.request)
            .await
            .is_err()
    );
    let me = recovery_endpoint(&member).await;
    let re = recovery_endpoint(&node).await;
    let (c, s) = native_connections::control_pair(&re, &me, MANAGEMENT_RECOVERY_ALPN).await;
    let (restored, _) = tokio::join!(
        node.restore_management(&c),
        send_history_fixture(
            &s,
            &root,
            original.anchor,
            me.id(),
            old.authorization,
            &old_history
        )
    );
    assert!(restored.is_err());
    assert_eq!(node.status(), before);
    assert!(node.recovery_progress().await.is_err());
    re.close().await;
    me.close().await;
    let me = recovery_endpoint(&member).await;
    let re = recovery_endpoint(&node).await;
    let (c, s) = native_connections::control_pair(&re, &me, MANAGEMENT_RECOVERY_ALPN).await;
    let (restored, served) = tokio::join!(
        node.restore_management(&c),
        member.serve_management_recovery(&s)
    );
    assert!(restored.is_err() && served.is_err());
    assert_eq!(node.status(), before);
    re.close().await;
    me.close().await;
    node.close().await;
    let node = NativeNetwork::open(dir.path().join("recovering"))
        .await
        .unwrap();
    assert!(node.status().members.contains(&(target, Access::read())));
    assert!(node.recovery_progress().await.is_err());
    node.close().await;
    member.close().await;
}

#[tokio::test]
async fn completed_recovery_retries_same_root_grant_without_duplicate_add() {
    let (dir, root, original, mut member) = security_fixture().await;
    let me = recovery_endpoint(&member).await;
    let credential = GenesisCredential::from_saved(*root.as_bytes(), original.anchor.genesis);
    let rp = dir.path().join("recovering");
    let mut node = NativeNetwork::recover(&rp, &credential, me.id())
        .await
        .unwrap();
    let re = recovery_endpoint(&node).await;
    let (c, s) = native_connections::control_pair(&re, &me, MANAGEMENT_RECOVERY_ALPN).await;
    let (restored, served) = tokio::join!(
        node.restore_management(&c),
        member.serve_management_recovery(&s)
    );
    let original_result = restored.unwrap();
    assert_eq!(served.unwrap().authorization, original_result.authorization);
    re.close().await;
    me.close().await;
    node.close().await;
    member.close().await;
    let mut node = NativeNetwork::open(&rp).await.unwrap();
    let mut member = NativeNetwork::open(dir.path().join("member"))
        .await
        .unwrap();
    let re = recovery_endpoint(&node).await;
    let me = recovery_endpoint(&member).await;
    let (c, s) = native_connections::control_pair(&re, &me, MANAGEMENT_RECOVERY_ALPN).await;
    let (restored, served) = tokio::join!(
        node.restore_management(&c),
        member.serve_management_recovery(&s)
    );
    assert_eq!(restored.unwrap(), original_result);
    assert_eq!(served.unwrap(), original_result);
    assert_eq!(node.status().applied_count, 3);
    assert_eq!(member.status().applied_count, 3);
    assert!(member.manual_requests().await.unwrap().is_empty());
    re.close().await;
    me.close().await;
    node.close().await;
    member.close().await;
}

#[tokio::test]
async fn both_offline_old_administrators_survive_recovery_and_root_confirmation_is_explicit() {
    use miocube_native::daily_management::ManagementError;
    let dir = tempfile::tempdir().unwrap();
    let cp = dir.path().join("original");
    let mut original = NativeNetwork::create(&cp).await.unwrap();
    let mut member = ordinary_member(&mut original, &dir.path().join("ordinary")).await;
    let mut old_admin = ordinary_member(&mut original, &dir.path().join("second-admin")).await;
    let first_id = original.status().node_id;
    let second_id = old_admin.status().node_id;
    let anchor = original.status().anchor;
    let mut session = original.begin_management_session();
    original
        .confirm_genesis_action(
            &mut session,
            original_backup(&cp),
            ManagementAction::AppointAdministrator(second_id),
            Duration::from_secs(60),
        )
        .unwrap();
    original
        .manage(
            &mut session,
            ManagementAction::AppointAdministrator(second_id),
        )
        .await
        .unwrap();
    replicate(&original, &mut member).await;
    replicate(&original, &mut old_admin).await;
    assert!(
        old_admin
            .status()
            .members
            .contains(&(second_id, Access::manage()))
    );
    let backup = original_backup(&cp);
    original.close().await;
    old_admin.close().await;
    let me = local_endpoint(&member).await;
    let mut node = NativeNetwork::recover(dir.path().join("new-device"), &backup, me.id())
        .await
        .unwrap();
    let re = local_endpoint(&node).await;
    let (c, s) = native_connections::control_pair(&re, &me, MANAGEMENT_RECOVERY_ALPN).await;
    let (restored, served) = tokio::join!(
        node.restore_management(&c),
        member.serve_management_recovery(&s)
    );
    assert_eq!(restored.unwrap().stage, RecoveryStage::Complete);
    served.unwrap();
    assert_eq!(node.status().anchor, anchor);
    assert!(
        node.status()
            .members
            .contains(&(first_id, Access::manage()))
    );
    assert!(
        node.status()
            .members
            .contains(&(second_id, Access::manage()))
    );
    assert_ne!(node.status().node_id, anchor.root);
    let target = p2panda_core::SigningKey::generate().verifying_key();
    let mut session = node.begin_management_session();
    assert!(matches!(
        node.manage(&mut session, ManagementAction::AppointAdministrator(target))
            .await,
        Err(ManagementError::ElevationRequired)
    ));
    node.confirm_genesis_action(
        &mut session,
        original_backup(&cp),
        ManagementAction::AppointAdministrator(target),
        Duration::from_secs(60),
    )
    .unwrap();
    node.manage(&mut session, ManagementAction::AppointAdministrator(target))
        .await
        .unwrap();
    assert!(
        node.status()
            .members
            .contains(&(first_id, Access::manage()))
    );
    assert!(
        node.status()
            .members
            .contains(&(second_id, Access::manage()))
    );
    re.close().await;
    me.close().await;
    node.close().await;
    member.close().await;
}

#[tokio::test]
async fn different_node_cannot_use_another_devices_recovery_connection() {
    let (dir, root, original, mut member) = security_fixture().await;
    let me = recovery_endpoint(&member).await;
    let credential = GenesisCredential::from_saved(*root.as_bytes(), original.anchor.genesis);
    let a = NativeNetwork::recover(dir.path().join("device-a"), &credential, me.id())
        .await
        .unwrap();
    let mut b = NativeNetwork::recover(dir.path().join("device-b"), &credential, me.id())
        .await
        .unwrap();
    let ae = recovery_endpoint(&a).await;
    let (c, s) = native_connections::control_pair(&ae, &me, MANAGEMENT_RECOVERY_ALPN).await;
    let before = member.status();
    let (restored, served) = tokio::join!(
        b.restore_management(&c),
        member.serve_management_recovery(&s)
    );
    assert!(restored.is_err() && served.is_err());
    assert_eq!(member.status(), before);
    assert_eq!(a.status().applied_count, 0);
    assert_eq!(b.status().applied_count, 0);
    assert_eq!(
        b.recovery_progress().await.unwrap().stage,
        RecoveryStage::AwaitingProof
    );
    ae.close().await;
    me.close().await;
    a.close().await;
    b.close().await;
    member.close().await;
}

#[tokio::test]
async fn another_legitimate_member_cannot_replace_pinned_recovery_contact() {
    let (dir, root, original, member) = security_fixture().await;
    let mut creator = NativeNetwork::open(dir.path().join("creator"))
        .await
        .unwrap();
    let mut alternate = ordinary_member(&mut creator, &dir.path().join("alternate")).await;
    creator.close().await;
    let me = recovery_endpoint(&member).await;
    let ae = recovery_endpoint(&alternate).await;
    let credential = GenesisCredential::from_saved(*root.as_bytes(), original.anchor.genesis);
    let mut node = NativeNetwork::recover(dir.path().join("recovering"), &credential, me.id())
        .await
        .unwrap();
    let re = recovery_endpoint(&node).await;
    let (c, s) = native_connections::control_pair(&re, &ae, MANAGEMENT_RECOVERY_ALPN).await;
    let before = alternate.status();
    let (restored, served) = tokio::join!(
        node.restore_management(&c),
        alternate.serve_management_recovery(&s)
    );
    assert!(restored.is_err() && served.is_err());
    assert_eq!(alternate.status(), before);
    assert_eq!(node.status().applied_count, 0);
    assert_eq!(
        node.recovery_progress().await.unwrap().stage,
        RecoveryStage::AwaitingProof
    );
    re.close().await;
    me.close().await;
    ae.close().await;
    node.close().await;
    member.close().await;
    alternate.close().await;
}

#[tokio::test]
async fn member_without_retained_current_secret_fails_closed_without_history_delivery() {
    let (dir, root, original, member) = security_fixture().await;
    member.close().await;
    // A genuine loss of the only online provider's private material is not
    // repaired by its signed membership history or the root backup alone.
    std::fs::remove_file(dir.path().join("member/admission.material")).unwrap();
    let mut member = NativeNetwork::open(dir.path().join("member"))
        .await
        .unwrap();
    assert_eq!(member.admission_stage(), AdmissionStage::PendingMaterials);
    let me = recovery_endpoint(&member).await;
    let credential = GenesisCredential::from_saved(*root.as_bytes(), original.anchor.genesis);
    let rp = dir.path().join("recovering");
    let mut node = NativeNetwork::recover(&rp, &credential, me.id())
        .await
        .unwrap();
    assert!(
        node.begin_rejoin(ManualInvitation {
            anchor: original.anchor,
            contact: me.id()
        })
        .await
        .is_err()
    );
    let re = recovery_endpoint(&node).await;
    let (c, s) = native_connections::control_pair(&re, &me, MANAGEMENT_RECOVERY_ALPN).await;
    let before = member.status();
    let (restored, served) = tokio::join!(
        node.restore_management(&c),
        member.serve_management_recovery(&s)
    );
    assert!(restored.is_err() && served.is_err());
    assert_eq!(member.status(), before);
    assert_eq!(node.status().applied_count, 0);
    assert_eq!(
        node.recovery_progress().await.unwrap().stage,
        RecoveryStage::AwaitingProof
    );
    assert_eq!(node.admission_stage(), AdmissionStage::AwaitingApproval);
    re.close().await;
    me.close().await;
    node.close().await;
    let node = NativeNetwork::open(&rp).await.unwrap();
    assert_eq!(
        node.recovery_progress().await.unwrap().stage,
        RecoveryStage::AwaitingProof
    );
    node.close().await;
    member.close().await;
}

#[tokio::test]
async fn completed_recovery_after_effective_removal_can_rejoin_with_fresh_ordinary_approval() {
    let (dir, root, original, mut member) = security_fixture().await;
    let me = recovery_endpoint(&member).await;
    let credential = GenesisCredential::from_saved(*root.as_bytes(), original.anchor.genesis);
    let rp = dir.path().join("recovering");
    let mut node = NativeNetwork::recover(&rp, &credential, me.id())
        .await
        .unwrap();
    let re = recovery_endpoint(&node).await;
    let (c, s) = native_connections::control_pair(&re, &me, MANAGEMENT_RECOVERY_ALPN).await;
    let (restored, served) = tokio::join!(
        node.restore_management(&c),
        member.serve_management_recovery(&s)
    );
    let old = restored.unwrap();
    served.unwrap();
    re.close().await;
    me.close().await;
    let identity = node.status().node_id;
    let mut session = node.begin_management_session();
    node.confirm_genesis_action(
        &mut session,
        GenesisCredential::from_saved(*root.as_bytes(), original.anchor.genesis),
        ManagementAction::AppointAdministrator(member.status().node_id),
        Duration::from_secs(60),
    )
    .unwrap();
    node.manage(
        &mut session,
        ManagementAction::AppointAdministrator(member.status().node_id),
    )
    .await
    .unwrap();
    replicate(&node, &mut member).await;
    node.confirm_genesis_action(
        &mut session,
        GenesisCredential::from_saved(*root.as_bytes(), original.anchor.genesis),
        ManagementAction::RemoveMember(identity),
        Duration::from_secs(60),
    )
    .unwrap();
    node.manage(&mut session, ManagementAction::RemoveMember(identity))
        .await
        .unwrap();
    // The valid new administrator learns the actual signed removal through
    // public record receipt; a removed node cannot open normal LogSync.
    let removal = node
        .management_history()
        .await
        .unwrap()
        .last()
        .unwrap()
        .clone();
    member
        .ingest_management_record(removal.header(), removal.body())
        .await
        .unwrap();
    assert!(node.recovery_progress().await.is_err());
    assert!(
        member
            .served_management_recovery(old.request)
            .await
            .is_err()
    );
    assert_eq!(node.admission_stage(), AdmissionStage::AwaitingApproval);
    node.close().await;
    let mut node = NativeNetwork::open(&rp).await.unwrap();
    let before = node.status();
    assert_eq!(before.node_id, identity);
    let invitation = member.manual_invitation().unwrap();
    node.begin_rejoin(invitation).await.unwrap();
    assert_eq!(node.status(), before); // Preparing a request grants no membership.
    node.close().await;
    let mut node = NativeNetwork::open(&rp).await.unwrap();
    assert_eq!(node.status(), before);
    let ne = local_endpoint(&node).await;
    let me = local_endpoint(&member).await;
    let (c, s) = native_connections::control_pair(&ne, &me, ADMISSION_REQUEST_ALPN).await;
    let (requested, served) = tokio::join!(
        node.request_manual_admission(&c),
        member.serve_manual_admission(&s)
    );
    assert!(matches!(
        requested.unwrap(),
        ManualExchange::AwaitingApproval
    ));
    served.unwrap();
    let request = member.manual_requests().await.unwrap().pop().unwrap();
    assert_eq!(request.applicant, identity);
    assert_ne!(request.request_id, old.request.attempt);
    let fresh = member.approve_manual_admission(&request).await.unwrap();
    assert_ne!(Some(fresh.authorization), old.authorization);
    let receive = async {
        let ManualExchange::Materials(material) = node.request_manual_admission(&c).await.unwrap()
        else {
            panic!("fresh approval material")
        };
        node.complete_manual_admission(material).await.unwrap();
    };
    let (_, served) = tokio::join!(receive, member.serve_manual_admission(&s));
    served.unwrap();
    assert_eq!(node.admission_stage(), AdmissionStage::Complete);
    assert!(node.status().members.contains(&(identity, Access::read())));
    assert!(
        !node
            .status()
            .members
            .contains(&(identity, Access::manage()))
    );
    assert_eq!(node.status().anchor, original.anchor);
    assert!(node.recovery_progress().await.is_err());
    assert!(
        member
            .served_management_recovery(old.request)
            .await
            .is_err()
    );
    ne.close().await;
    me.close().await;
    node.close().await;
    let node = NativeNetwork::open(&rp).await.unwrap();
    assert_eq!(node.status().node_id, identity);
    assert_eq!(node.admission_stage(), AdmissionStage::Complete);
    assert!(node.status().members.contains(&(identity, Access::read())));
    assert!(node.recovery_progress().await.is_err());
    node.close().await;
    member.close().await;
}

#[cfg(feature = "replica-test-hooks")]
async fn removed_recovery_for_rejoin() -> (
    tempfile::TempDir,
    NativeNetwork,
    NativeNetwork,
    miocube_native::management_recovery::RecoveryProgress,
) {
    let (dir, root, original, mut member) = security_fixture().await;
    let me = recovery_endpoint(&member).await;
    let credential = GenesisCredential::from_saved(*root.as_bytes(), original.anchor.genesis);
    let rp = dir.path().join("recovering");
    let mut node = NativeNetwork::recover(&rp, &credential, me.id())
        .await
        .unwrap();
    let re = recovery_endpoint(&node).await;
    let (c, s) = native_connections::control_pair(&re, &me, MANAGEMENT_RECOVERY_ALPN).await;
    let (restored, served) = tokio::join!(
        node.restore_management(&c),
        member.serve_management_recovery(&s)
    );
    let old = restored.unwrap();
    served.unwrap();
    re.close().await;
    me.close().await;
    let identity = node.status().node_id;
    let mut session = node.begin_management_session();
    node.confirm_genesis_action(
        &mut session,
        GenesisCredential::from_saved(*root.as_bytes(), original.anchor.genesis),
        ManagementAction::AppointAdministrator(member.status().node_id),
        Duration::from_secs(60),
    )
    .unwrap();
    node.manage(
        &mut session,
        ManagementAction::AppointAdministrator(member.status().node_id),
    )
    .await
    .unwrap();
    replicate(&node, &mut member).await;
    node.confirm_genesis_action(
        &mut session,
        GenesisCredential::from_saved(*root.as_bytes(), original.anchor.genesis),
        ManagementAction::RemoveMember(identity),
        Duration::from_secs(60),
    )
    .unwrap();
    node.manage(&mut session, ManagementAction::RemoveMember(identity))
        .await
        .unwrap();
    // The valid new administrator learns the actual signed removal through
    // public record receipt; a removed node cannot open normal LogSync.
    let removal = node
        .management_history()
        .await
        .unwrap()
        .last()
        .unwrap()
        .clone();
    member
        .ingest_management_record(removal.header(), removal.body())
        .await
        .unwrap();
    assert!(node.recovery_progress().await.is_err());
    assert!(
        member
            .served_management_recovery(old.request)
            .await
            .is_err()
    );
    assert_eq!(node.admission_stage(), AdmissionStage::AwaitingApproval);
    (dir, node, member, old)
}

#[cfg(feature = "replica-test-hooks")]
#[tokio::test]
async fn process_exit_before_and_after_ordinary_binding_publication_reopens_fresh_rejoin() {
    let (dir, mut node, mut admin, old) = removed_recovery_for_rejoin().await;
    let rp = dir.path().join("recovering");
    let before = node.status();
    let invitation = admin.manual_invitation().unwrap();
    let invitation_path = dir.path().join("fresh-trusted-invitation");
    std::fs::write(&invitation_path, invitation.encode()).unwrap();

    // Before publication, begin_rejoin must be retryable. After publication,
    // the same fresh binding must be ready to use without another begin_rejoin.
    for point in [
        RecordCheckpoint::RecoveryRejoinPrepared,
        RecordCheckpoint::RecoveryRejoinPublished,
    ] {
        node.close().await;
        let output = tokio::time::timeout(
            Duration::from_secs(20),
            recovery_checkpoint_command()
                .env("MIO36_NODE_PATH", &rp)
                .env("MIO36_CHECKPOINT", format!("{point:?}"))
                .env("MIO36_REJOIN_INVITATION_PATH", &invitation_path)
                .output(),
        )
        .await
        .expect("rejoin worker exits at the requested publication boundary")
        .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(86), "{stderr}");
        assert!(
            stderr.contains(&format!("MIO36_CRASH actual_process_exit_at={point:?}")),
            "{stderr}"
        );
        node = NativeNetwork::open(&rp).await.unwrap();
        assert_eq!(node.status(), before);
        assert_eq!(node.admission_stage(), AdmissionStage::AwaitingApproval);
        assert!(node.recovery_progress().await.is_err());
    }
    let ne = local_endpoint(&node).await;
    let ae = local_endpoint(&admin).await;
    let (c, s) = native_connections::control_pair(&ne, &ae, ADMISSION_REQUEST_ALPN).await;
    let (requested, served) = tokio::join!(
        node.request_manual_admission(&c),
        admin.serve_manual_admission(&s)
    );
    assert!(matches!(
        requested.unwrap(),
        ManualExchange::AwaitingApproval
    ));
    served.unwrap();
    let request = admin.manual_requests().await.unwrap().pop().unwrap();
    assert_eq!(request.applicant, before.node_id);
    assert_ne!(request.request_id, old.request.attempt);
    ne.close().await;
    ae.close().await;
    node.close().await;
    let mut node = NativeNetwork::open(&rp).await.unwrap();
    let ne = local_endpoint(&node).await;
    let ae = local_endpoint(&admin).await;
    let (c, s) = native_connections::control_pair(&ne, &ae, ADMISSION_REQUEST_ALPN).await;
    let (requested, served) = tokio::join!(
        node.request_manual_admission(&c),
        admin.serve_manual_admission(&s)
    );
    assert!(matches!(
        requested.unwrap(),
        ManualExchange::AwaitingApproval
    ));
    served.unwrap();
    assert_eq!(
        admin.manual_requests().await.unwrap(),
        vec![request.clone()]
    );
    let approved = admin.approve_manual_admission(&request).await.unwrap();
    assert_ne!(Some(approved.authorization), old.authorization);
    let receive = async {
        let ManualExchange::Materials(material) = node.request_manual_admission(&c).await.unwrap()
        else {
            panic!("fresh approval")
        };
        node.complete_manual_admission(material).await.unwrap();
    };
    let (_, served) = tokio::join!(receive, admin.serve_manual_admission(&s));
    served.unwrap();
    assert!(
        node.status()
            .members
            .contains(&(before.node_id, Access::read()))
    );
    assert!(
        !node
            .status()
            .members
            .contains(&(before.node_id, Access::manage()))
    );
    assert!(admin.served_management_recovery(old.request).await.is_err());
    ne.close().await;
    ae.close().await;
    node.close().await;
    let node = NativeNetwork::open(&rp).await.unwrap();
    assert_eq!(node.admission_stage(), AdmissionStage::Complete);
    assert_eq!(node.status().node_id, before.node_id);
    assert_eq!(node.status().anchor, before.anchor);
    assert!(
        node.status()
            .members
            .contains(&(before.node_id, Access::read()))
    );
    node.close().await;
    admin.close().await;
}
